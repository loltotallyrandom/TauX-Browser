#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use scraper::{Html, Selector, ElementRef};
use serde::Serialize;

#[derive(Serialize)]
struct PageResult {
    html: String,
    links: Vec<String>,
    title: String,
}

#[tauri::command]
async fn fetch_page(url: String) -> Result<PageResult, String> {
    let client = reqwest::Client::builder()
        .user_agent("QuarkBrowser/0.1")
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|e| e.to_string())?;

    let res = client.get(&url).send().await.map_err(|e| e.to_string())?;
    let body = res.text().await.map_err(|e| e.to_string())?;

    let doc = Html::parse_document(&body);

    // title
    let title_sel = Selector::parse("title").unwrap();
    let title = doc.select(&title_sel)
        .next()
        .map(|e| e.text().collect::<String>().trim().to_string())
        .unwrap_or_default();

    // render content + collect links
    let mut html_out = String::new();
    let mut links: Vec<String> = Vec::new();

    let body_sel = Selector::parse("body").unwrap();
    if let Some(body_el) = doc.select(&body_sel).next() {
        render_node(body_el, &mut html_out, &mut links, &url);
    }

    Ok(PageResult { html: html_out, links, title })
}

fn render_node(el: ElementRef, out: &mut String, links: &mut Vec<String>, base_url: &str) {
    let skip_tags = ["script", "style", "noscript", "nav", "footer", "head", "svg", "iframe", "header"];
    let block_tags = ["p", "div", "section", "article", "main", "li", "br", "tr", "blockquote"];
    let heading_tags = ["h1", "h2", "h3", "h4"];

    for child in el.children() {
        if let Some(el) = scraper::ElementRef::wrap(child) {
            let tag = el.value().name();
            if skip_tags.contains(&tag) { continue; }

            if heading_tags.contains(&tag) {
                out.push_str("<div class='page-heading'>");
                let dashes = match tag { "h1" => "───", "h2" => "──", _ => "─" };
                out.push_str(dashes);
                out.push(' ');
                out.push_str(&el.text().collect::<String>().trim().replace('<', "&lt;"));
                out.push_str("</div>");
                continue;
            }

            if tag == "a" {
                let href = el.value().attr("href").unwrap_or("").to_string();
                let text = el.text().collect::<String>().trim().to_string();
                if text.is_empty() { continue; }
                let abs = resolve_href(&href, base_url);
                let idx = links.len();
                links.push(abs);
                out.push_str(&format!(
                    "<span class='page-link' data-idx='{idx}'>{}</span>",
                    text.replace('<', "&lt;")
                ));
                continue;
            }

            if tag == "hr" {
                out.push_str("<span class='page-divider muted'>────────────────────────────────</span><br>");
                continue;
            }

            if block_tags.contains(&tag) {
                render_node(el, out, links, base_url);
                out.push_str("<br>");
                continue;
            }

            render_node(el, out, links, base_url);
        } else if let Some(text) = child.value().as_text() {
            let t = text.trim();
            if !t.is_empty() {
                out.push_str(&t.replace('<', "&lt;"));
                out.push(' ');
            }
        }
    }
}

fn resolve_href(href: &str, base: &str) -> String {
    if href.starts_with("http") { return href.to_string(); }
    if href.starts_with("//") { return format!("https:{}", href); }
    if href.starts_with('/') {
        if let Ok(u) = url::Url::parse(base) {
            return format!("{}://{}{}", u.scheme(), u.host_str().unwrap_or(""), href);
        }
    }
    href.to_string()
}

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![fetch_page])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
