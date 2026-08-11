use glib::object::ObjectExt;
use glib::translate::*;
use webkit2gtk_webextension::{WebExtension, WebPage, URIRequest};
use webkit2gtk_webextension::ffi::{WebKitURIRequest, WebKitWebExtension};
use glib::ToValue;

// The typed `WebPage::connect_send_request` does not exist in this crate
// version (its bindings are auto-generated and incomplete for this signal),
// so we connect to the signal by its raw string name and pull the
// WebKitURIRequest pointer out ourselves via the ffi/sys layer.

// IMPORTANT: WebKit calls this via the C ABI, which passes a raw
// `WebKitWebExtension*` pointer - NOT the glib-rs safe wrapper struct.
// Taking `&WebExtension` directly here was reinterpreting raw pointer
// bytes as if they were the wrapper (wrong layout), which is why the
// GType lookup was garbage. We take the raw pointer and convert it
// properly with `from_glib_none`, which is the standard gtk-rs pattern
// for FFI entry points.
#[no_mangle]
pub extern "C" fn webkit_web_extension_initialize(extension: *mut WebKitWebExtension) {
    eprintln!(">>> QUARK_EXTENSION: webkit_web_extension_initialize called <<<");
    let extension: WebExtension = unsafe { from_glib_none(extension) };
    extension.connect_local("page-created", false, move |values| {
        eprintln!(">>> QUARK_EXTENSION: page-created fired <<<");
        // values[0] = the WebExtension itself, values[1] = the new WebPage
        if let Ok(page) = values[1].get::<WebPage>() {
            page.connect_local("send-request", false, move |req_values| {
                // req_values[0] = WebPage, req_values[1] = WebKitURIRequest,
                // req_values[2] = WebKitURIResponse (redirect) or None
                if let Ok(request) = req_values[1].get::<URIRequest>() {
                    let request_ptr: *mut WebKitURIRequest =
                        ToGlibPtr::<*mut WebKitURIRequest>::to_glib_none(&request).0;
                    unsafe {
                        if !request_ptr.is_null() {
                            rewrite_headers(request_ptr);
                        }
                    }
                }
                // false = do not cancel the request, let it continue
                Some(false.to_value())
            });
        }
        None
    });
}

unsafe fn rewrite_headers(request: *mut WebKitURIRequest) {
    use webkit2gtk_webextension::ffi::webkit_uri_request_get_http_headers;
    use soup3_sys::{soup_message_headers_replace, SoupMessageHeaders};

    let headers: *mut SoupMessageHeaders = webkit_uri_request_get_http_headers(request);
    if headers.is_null() {
        return;
    }

    // NOTE: We deliberately do NOT rewrite Accept / Accept-Encoding /
    // Accept-Language here anymore. Four separate tests (a rough guess,
    // a guess + fixed encoding, and the exact real Brave/Chromium values)
    // all scored WORSE on EFF's Cover Your Tracks HTTP_ACCEPT_HEADERS
    // metric than WebKitGTK's own untouched defaults (9.65 bits baseline
    // vs 15.52-18.33 bits spoofed). That metric measures rarity within
    // EFF's actual visitor dataset, not correctness - and apparently a
    // meaningful cluster of that dataset already shares WebKitGTK's
    // default trio, while "Chrome headers on a non-Chrome TLS/network
    // stack" is a rarer, more suspicious combination. Leaving these three
    // alone is the empirically better choice here.

    // Chrome sends these Client Hints headers on every request since v90+.
    // Their absence, despite our UA claiming Chrome 124, is a separate
    // inconsistency not covered by the HTTP_ACCEPT_HEADERS metric above -
    // keeping these.
    let sec_ch_ua = std::ffi::CString::new("sec-ch-ua").unwrap();
    let sec_ch_ua_val = std::ffi::CString::new(
        "\"Chromium\";v=\"124\", \"Not-A.Brand\";v=\"99\""
    ).unwrap();
    soup_message_headers_replace(headers, sec_ch_ua.as_ptr(), sec_ch_ua_val.as_ptr());

    let sec_ch_ua_mobile = std::ffi::CString::new("sec-ch-ua-mobile").unwrap();
    let sec_ch_ua_mobile_val = std::ffi::CString::new("?0").unwrap();
    soup_message_headers_replace(headers, sec_ch_ua_mobile.as_ptr(), sec_ch_ua_mobile_val.as_ptr());

    let sec_ch_ua_platform = std::ffi::CString::new("sec-ch-ua-platform").unwrap();
    let sec_ch_ua_platform_val = std::ffi::CString::new("\"Linux\"").unwrap();
    soup_message_headers_replace(headers, sec_ch_ua_platform.as_ptr(), sec_ch_ua_platform_val.as_ptr());

    // Sec-Fetch-* headers - also standard on modern Chrome navigation requests
    let sec_fetch_dest = std::ffi::CString::new("Sec-Fetch-Dest").unwrap();
    let sec_fetch_dest_val = std::ffi::CString::new("document").unwrap();
    soup_message_headers_replace(headers, sec_fetch_dest.as_ptr(), sec_fetch_dest_val.as_ptr());

    let sec_fetch_mode = std::ffi::CString::new("Sec-Fetch-Mode").unwrap();
    let sec_fetch_mode_val = std::ffi::CString::new("navigate").unwrap();
    soup_message_headers_replace(headers, sec_fetch_mode.as_ptr(), sec_fetch_mode_val.as_ptr());

    let sec_fetch_site = std::ffi::CString::new("Sec-Fetch-Site").unwrap();
    let sec_fetch_site_val = std::ffi::CString::new("none").unwrap();
    soup_message_headers_replace(headers, sec_fetch_site.as_ptr(), sec_fetch_site_val.as_ptr());

    let sec_fetch_user = std::ffi::CString::new("Sec-Fetch-User").unwrap();
    let sec_fetch_user_val = std::ffi::CString::new("?1").unwrap();
    soup_message_headers_replace(headers, sec_fetch_user.as_ptr(), sec_fetch_user_val.as_ptr());
}
