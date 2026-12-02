//! Markdown → HTML. Local images and links are rewritten so the webview can use them:
//! images become asset-protocol URLs, links to local files become `mdv-open:` URLs
//! that the UI intercepts.

use std::path::{Component, Path, PathBuf};

use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use pulldown_cmark::{html, CowStr, Event, Options, Parser, Tag};
use serde::Serialize;

#[derive(Serialize)]
pub struct Rendered {
    pub html: String,
}

/// Rendering context threaded through all rewrite helpers.
struct Ctx<'a> {
    /// Directory containing the Markdown file being rendered.
    base: &'a Path,
    /// Opened project root (for resolving `/`-absolute paths).
    root: Option<&'a Path>,
    /// Full URL prefixes to strip (from `.folio.json`).
    url_prefixes: &'a [String],
}

pub fn render_file(path: &Path, root: Option<&Path>, url_prefixes: &[String]) -> std::io::Result<Rendered> {
    let bytes = std::fs::read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    let base = path.parent().unwrap_or_else(|| Path::new("/"));
    Ok(render(&text, base, root, url_prefixes))
}

pub fn render(src: &str, base: &Path, root: Option<&Path>, url_prefixes: &[String]) -> Rendered {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_FOOTNOTES);
    opts.insert(Options::ENABLE_GFM);

    let ctx = Ctx { base, root, url_prefixes };

    let parser = Parser::new_ext(strip_front_matter(src), opts).map(|ev| match ev {
        Event::Start(Tag::Image { link_type, dest_url, title, id }) => Event::Start(Tag::Image {
            link_type,
            dest_url: rewrite_image(dest_url, &ctx),
            title,
            id,
        }),
        Event::Start(Tag::Link { link_type, dest_url, title, id }) => Event::Start(Tag::Link {
            link_type,
            dest_url: rewrite_link(dest_url, &ctx),
            title,
            id,
        }),
        other => other,
    });

    let mut out = String::with_capacity(src.len() * 3 / 2);
    html::push_html(&mut out, parser);
    Rendered { html: rewrite_html_img_src(&out, &ctx) }
}

/// Drops a leading YAML front-matter block (`---` … `---`).
fn strip_front_matter(src: &str) -> &str {
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let Some(rest) = src.strip_prefix("---\n").or_else(|| src.strip_prefix("---\r\n")) else {
        return src;
    };
    let mut offset = src.len() - rest.len();
    for line in rest.split_inclusive('\n') {
        offset += line.len();
        let t = line.trim_end();
        if t == "---" || t == "..." {
            return &src[offset..];
        }
    }
    src
}

fn is_external(url: &str) -> bool {
    url.starts_with('#')
        || url.contains("://")
        || ["mailto:", "tel:", "data:"].iter().any(|s| url.starts_with(s))
}

/// If `url` matches a configured URL prefix, strips it and returns the remaining path.
/// e.g. "https://backlog.example.com/files/PROJECT/image.png" → "/image.png"
fn strip_url_prefix<'a>(url: &'a str, prefixes: &[String]) -> Option<&'a str> {
    for prefix in prefixes {
        if let Some(rest) = url.strip_prefix(prefix.as_str()) {
            return Some(if rest.is_empty() { "/" } else { rest });
        }
    }
    None
}

fn resolve(base: &Path, url: &str, root: Option<&Path>) -> PathBuf {
    let decoded = percent_decode_str(url).decode_utf8_lossy();
    // Absolute paths (e.g. Backlog-style `/images/photo.png`) are resolved from
    // the project root when one is known, not from the filesystem root.
    let anchor = if decoded.starts_with('/') {
        root.unwrap_or(base)
    } else {
        base
    };
    let joined = anchor.join(decoded.trim_start_matches('/'));
    // Lexically normalise `.` and `..` without touching the disk.
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn encode(p: &Path) -> String {
    utf8_percent_encode(&p.to_string_lossy(), NON_ALPHANUMERIC).to_string()
}

/// Rewrites `src` attributes in raw HTML `<img>` tags that slipped through as inline HTML.
fn rewrite_html_img_src(html: &str, ctx: &Ctx<'_>) -> String {
    use std::sync::OnceLock;
    use regex::Regex;
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r#"(?i)(<img\b[^>]*?\bsrc\s*=\s*)(?:"([^"]*?)"|'([^']*?)')"#).unwrap()
    });
    re.replace_all(html, |caps: &regex::Captures| {
        let head = &caps[1];
        let (q, url) = if let Some(m) = caps.get(2) { ('"', m.as_str()) }
                        else { ('\'', caps.get(3).map(|m| m.as_str()).unwrap_or("")) };
        // Strip configured URL prefix if matched; otherwise skip non-local URLs.
        let local_url = match strip_url_prefix(url, ctx.url_prefixes) {
            Some(stripped) => stripped,
            None if is_external(url) => return caps[0].to_string(),
            None => url,
        };
        let path = resolve(ctx.base, local_url.split(['?', '#']).next().unwrap_or(""), ctx.root);
        let prefix = if cfg!(windows) { "http://asset.localhost/" } else { "asset://localhost/" };
        format!("{head}{q}{prefix}{}{q}", encode(&path))
    }).into_owned()
}

fn rewrite_image<'a>(url: CowStr<'a>, ctx: &Ctx<'_>) -> CowStr<'a> {
    if url.is_empty() { return url; }
    let local_url = match strip_url_prefix(&url, ctx.url_prefixes) {
        Some(stripped) => stripped.to_owned().into(),
        None if is_external(&url) => return url,
        None => url.clone(),
    };
    let path = resolve(ctx.base, local_url.split(['?', '#']).next().unwrap_or(""), ctx.root);
    let prefix = if cfg!(windows) { "http://asset.localhost/" } else { "asset://localhost/" };
    format!("{prefix}{}", encode(&path)).into()
}

fn rewrite_link<'a>(url: CowStr<'a>, ctx: &Ctx<'_>) -> CowStr<'a> {
    if url.is_empty() { return url; }
    let local_url: CowStr = match strip_url_prefix(&url, ctx.url_prefixes) {
        Some(stripped) => stripped.to_owned().into(),
        None if is_external(&url) => return url,
        None => url.clone(),
    };
    let (path_part, fragment) = match local_url.split_once('#') {
        Some((p, f)) => (p, Some(f)),
        None => (local_url.as_ref(), None),
    };
    let path = resolve(ctx.base, path_part, ctx.root);
    let mut href = format!("mdv-open:{}", encode(&path));
    if let Some(f) = fragment {
        href.push('#');
        href.push_str(f);
    }
    href.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_gfm() {
        let r = render("# Title\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n- [x] done\n\n~~old~~", Path::new("/d"), None, &[]);
        assert!(r.html.contains("<h1>Title</h1>"));
        assert!(r.html.contains("<table>"));
        assert!(r.html.contains("checkbox"));
        assert!(r.html.contains("<del>old</del>"));
    }

    #[test]
    fn strips_front_matter() {
        let r = render("---\ntitle: x\n---\n# Body", Path::new("/d"), None, &[]);
        assert!(!r.html.contains("title: x"));
        assert!(r.html.contains("<h1>Body</h1>"));
    }

    #[test]
    fn rewrites_raw_html_img_src() {
        let r = render("<img src=\"./photo.png\" alt=\"x\">", Path::new("/docs"), None, &[]);
        assert!(r.html.contains("asset://localhost/%2Fdocs%2Fphoto%2Epng"), "{}", r.html);
        let r2 = render("<img src=\"https://example.com/img.png\">", Path::new("/docs"), None, &[]);
        assert!(r2.html.contains("https://example.com/img.png"), "{}", r2.html);
    }

    #[test]
    fn resolves_absolute_path_from_root() {
        let root = Path::new("/project");
        let r = render("![img](/images/photo.png)", Path::new("/project/docs"), Some(root), &[]);
        assert!(r.html.contains("asset://localhost/%2Fproject%2Fimages%2Fphoto%2Epng"), "{}", r.html);
        let r2 = render("<img src=\"/assets/bg.png\">", Path::new("/project/docs"), Some(root), &[]);
        assert!(r2.html.contains("asset://localhost/%2Fproject%2Fassets%2Fbg%2Epng"), "{}", r2.html);
        let r3 = render("[page](/docs/other.md)", Path::new("/project/docs"), Some(root), &[]);
        assert!(r3.html.contains("mdv-open:%2Fproject%2Fdocs%2Fother%2Emd"), "{}", r3.html);
    }

    #[test]
    fn strips_configured_url_prefix() {
        let root = Path::new("/project");
        let prefixes = vec!["https://backlog.example.com/files/PROJECT".to_string()];
        // Markdown image with full URL
        let r = render(
            "![img](https://backlog.example.com/files/PROJECT/image.png)",
            Path::new("/project/docs"), Some(root), &prefixes,
        );
        assert!(r.html.contains("asset://localhost/%2Fproject%2Fimage%2Epng"), "{}", r.html);
        // Raw HTML img with full URL
        let r2 = render(
            "<img src=\"https://backlog.example.com/files/PROJECT/assets/bg.png\">",
            Path::new("/project/docs"), Some(root), &prefixes,
        );
        assert!(r2.html.contains("asset://localhost/%2Fproject%2Fassets%2Fbg%2Epng"), "{}", r2.html);
        // Unmatched external URL should be unchanged
        let r3 = render(
            "![img](https://other.example.com/image.png)",
            Path::new("/project/docs"), Some(root), &prefixes,
        );
        assert!(r3.html.contains("https://other.example.com/image.png"), "{}", r3.html);
    }

    #[test]
    fn rewrites_local_image_and_link() {
        let r = render("![pic](img/a%20b.png) [next](../other.md#sec) [web](https://x.y) [top](#a)", Path::new("/docs/sub"), None, &[]);
        assert!(r.html.contains("asset://localhost/%2Fdocs%2Fsub%2Fimg%2Fa%20b%2Epng"), "{}", r.html);
        assert!(r.html.contains("href=\"mdv-open:%2Fdocs%2Fother%2Emd#sec\""), "{}", r.html);
        assert!(r.html.contains("href=\"https://x.y\""));
        assert!(r.html.contains("href=\"#a\""));
    }
}
