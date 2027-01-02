//! Makes an uploaded SVG safe to serve.
//!
//! An SVG is a document: opened by its own URL it can run scripts, and ImageMagick fetches what it
//! links to. So it is rebuilt from an allowlist as it is parsed, never edited in place: SVG elements
//! that only draw are written out, and everything else (scripts, event handlers, embedded HTML,
//! animation, DOCTYPE, comments, other namespaces) is left behind. What can't be parsed is refused.

use anyhow::{Context, Result};
use quick_xml::escape::{escape, partial_escape};
use quick_xml::events::{BytesStart, Event};
use quick_xml::name::{Namespace, NamespaceResolver, ResolveResult};
use quick_xml::reader::NsReader;
use quick_xml::XmlVersion;
use std::path::Path;
use tempfile::{Builder as TempBuilder, TempPath};
use tokio::fs;
use tokio::io::AsyncReadExt;

/// The file was meant to be an SVG, and no safe one can be made of it. The caller's mistake, not
/// ours; the message holds nothing from the file.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SvgRefused(&'static str);

impl SvgRefused {
    pub fn reason(&self) -> &'static str {
        self.0
    }
}

const SVG_NS: &str = "http://www.w3.org/2000/svg";
const XLINK_NS: &str = "http://www.w3.org/1999/xlink";

/// What only draws. Not here on purpose: `script`, `foreignObject` (holds HTML), and the animation
/// elements (`animate`, `set`, ..), which can change an `href` after it was checked.
const ELEMENTS: &[&str] = &[
    "a",
    "circle",
    "clipPath",
    "defs",
    "desc",
    "ellipse",
    "feBlend",
    "feColorMatrix",
    "feComponentTransfer",
    "feComposite",
    "feConvolveMatrix",
    "feDiffuseLighting",
    "feDisplacementMap",
    "feDistantLight",
    "feDropShadow",
    "feFlood",
    "feFuncA",
    "feFuncB",
    "feFuncG",
    "feFuncR",
    "feGaussianBlur",
    "feImage",
    "feMerge",
    "feMergeNode",
    "feMorphology",
    "feOffset",
    "fePointLight",
    "feSpecularLighting",
    "feSpotLight",
    "feTile",
    "feTurbulence",
    "filter",
    "g",
    "image",
    "line",
    "linearGradient",
    "marker",
    "mask",
    "path",
    "pattern",
    "polygon",
    "polyline",
    "radialGradient",
    "rect",
    "stop",
    "style",
    "svg",
    "switch",
    "symbol",
    "text",
    "textPath",
    "title",
    "tspan",
    "use",
    "view",
];

/// Could this upload be served as markup? By what was declared, or by its first bytes: a browser
/// goes by the declared type and ImageMagick by the content, and no image format but SVG starts
/// with `<`. Nothing that looks like markup may be stored without passing [`sanitise_svg`].
#[tracing::instrument(skip_all, name = "image.svg.detect")]
pub async fn is_markup(path: &Path, extension: &str, mime_type: &str) -> Result<bool> {
    let essence = mime_type.split(';').next().unwrap_or_default().trim();
    if extension.eq_ignore_ascii_case(".svg") || essence.eq_ignore_ascii_case("image/svg+xml") {
        return Ok(true);
    }
    let mut head = Vec::new();
    fs::File::open(path)
        .await
        .with_context(|| format!("Failed to open {:?}", path))?
        .take(1024)
        .read_to_end(&mut head)
        .await
        .with_context(|| format!("Failed to read {:?}", path))?;
    Ok(starts_like_markup(&head))
}

fn starts_like_markup(head: &[u8]) -> bool {
    // Zero bytes are skipped with the whitespace, and the byte order marks: that covers UTF-16.
    head.iter().find(|b| {
        !matches!(
            b,
            0 | b' ' | b'\t' | b'\r' | b'\n' | 0xEF | 0xBB | 0xBF | 0xFE | 0xFF
        )
    }) == Some(&b'<')
}

/// Write a safe copy of the SVG at `input` to a new temp file, which is deleted when the path is
/// dropped. Fails with [`SvgRefused`] when `input` isn't an SVG that can be made safe.
#[tracing::instrument(skip_all, name = "image.svg.sanitise")]
pub async fn sanitise_svg(input: &Path) -> Result<TempPath> {
    let raw = fs::read(input)
        .await
        .with_context(|| format!("Failed to read SVG file: {:?}", input))?;

    // CPU-bound; run it on the blocking thread pool.
    let clean = tokio::task::spawn_blocking(move || {
        let text = std::str::from_utf8(&raw).map_err(|_| SvgRefused("The SVG is not UTF-8"))?;
        build_clean_svg(text)
    })
    .await
    .context("SVG sanitisation task panicked")??;

    let tmp = TempBuilder::new()
        .suffix(".svg")
        .tempfile()
        .context("Failed to create temp file for sanitised SVG")?;
    let dest_path = tmp.into_temp_path();

    fs::write(&dest_path, clean)
        .await
        .with_context(|| format!("Failed to write sanitised SVG to {:?}", dest_path))?;

    Ok(dest_path)
}

const MALFORMED: SvgRefused = SvgRefused("The SVG is not well-formed XML");

fn build_clean_svg(input: &str) -> Result<String, SvgRefused> {
    let mut reader = NsReader::from_str(input.trim_start_matches('\u{feff}'));
    let mut out = String::with_capacity(input.len());
    // Names of the elements open in the output.
    let mut open: Vec<String> = Vec::new();
    // Elements open inside one that is being left out.
    let mut skipping = 0usize;
    // The text of the `style` element being read.
    let mut css: Option<String> = None;

    loop {
        let event = reader.read_event().map_err(|_| MALFORMED)?;
        let text = match event {
            Event::Start(tag) => {
                if skipping > 0 || css.is_some() {
                    skipping += 1;
                } else if let Some(name) = allowed_element(&tag, reader.resolver()) {
                    check_root(&open, &out, &name)?;
                    if name == "style" {
                        css = Some(String::new());
                    } else {
                        write_tag(&mut out, &name, &tag, reader.resolver(), open.is_empty())?;
                        out.push('>');
                        open.push(name);
                    }
                } else {
                    skipping = 1;
                }
                continue;
            }
            Event::Empty(tag) => {
                if skipping == 0 && css.is_none() {
                    if let Some(name) = allowed_element(&tag, reader.resolver()) {
                        check_root(&open, &out, &name)?;
                        write_tag(&mut out, &name, &tag, reader.resolver(), open.is_empty())?;
                        out.push_str("/>");
                    }
                }
                continue;
            }
            Event::End(_) => {
                if skipping > 0 {
                    skipping -= 1;
                } else if let Some(css) = css.take() {
                    if css_is_local(&css) {
                        out.push_str("<style>");
                        out.push_str(&partial_escape(css.as_str()));
                        out.push_str("</style>");
                    }
                } else if let Some(name) = open.pop() {
                    out.push_str("</");
                    out.push_str(&name);
                    out.push('>');
                }
                continue;
            }
            Event::Text(t) => t.xml10_content().into_owned(),
            Event::CData(t) => t.xml10_content().into_owned(),
            Event::GeneralRef(r) => match r.resolve_char_ref().map_err(|_| MALFORMED)? {
                Some(c) => c.to_string(),
                None => match r.xml10_content().as_ref() {
                    "amp" => "&",
                    "lt" => "<",
                    "gt" => ">",
                    "quot" => "\"",
                    "apos" => "'",
                    _ => return Err(SvgRefused("The SVG uses an entity it can't define here")),
                }
                .to_string(),
            },
            Event::Eof => break,
            Event::Comment(_) | Event::Decl(_) | Event::PI(_) | Event::DocType(_) => continue,
        };
        if skipping > 0 {
            continue;
        }
        check_chars(&text)?;
        if let Some(css) = &mut css {
            css.push_str(&text);
        } else if !open.is_empty() {
            out.push_str(&partial_escape(text));
        }
    }

    if !open.is_empty() || skipping > 0 || css.is_some() {
        return Err(MALFORMED);
    }
    if out.is_empty() {
        return Err(SvgRefused("The file is not an SVG"));
    }
    Ok(out)
}

/// The one element at the top is `svg`.
fn check_root(open: &[String], out: &str, name: &str) -> Result<(), SvgRefused> {
    if open.is_empty() && (name != "svg" || !out.is_empty()) {
        return Err(SvgRefused("The file is not an SVG"));
    }
    Ok(())
}

/// The element's name without its prefix, if it is an SVG element we keep. No namespace at all
/// counts as SVG: files written by hand leave it out.
fn allowed_element(tag: &BytesStart, resolver: &NamespaceResolver) -> Option<String> {
    let (namespace, local) = resolver.resolve_element(tag.name());
    let svg = matches!(
        namespace,
        ResolveResult::Unbound | ResolveResult::Bound(Namespace(SVG_NS))
    );
    let local = local.into_inner();
    (svg && ELEMENTS.contains(&local)).then(|| local.to_string())
}

/// `<name` and the attributes that are safe, without the closing `>`. The output has no prefixes
/// but `xlink` and `xml`, so the root declares the two namespaces it needs and nothing else does.
fn write_tag(
    out: &mut String,
    name: &str,
    tag: &BytesStart,
    resolver: &NamespaceResolver,
    root: bool,
) -> Result<(), SvgRefused> {
    out.push('<');
    out.push_str(name);
    if root {
        out.push_str(&format!(" xmlns=\"{SVG_NS}\" xmlns:xlink=\"{XLINK_NS}\""));
    }
    let mut linked = false;
    for attribute in tag.attributes() {
        let attribute = attribute.map_err(|_| MALFORMED)?;
        let (local, prefix) = attribute.key.decompose();
        let local = local.into_inner();
        let key = match prefix.map(|p| p.into_inner()) {
            None if local == "xmlns" => continue,
            None => local.to_string(),
            Some("xml") if matches!(local, "space" | "lang") => format!("xml:{local}"),
            Some(prefix) if local == "href" => match resolver.resolve_attribute(attribute.key).0 {
                ResolveResult::Bound(Namespace(XLINK_NS)) => "xlink:href".to_string(),
                ResolveResult::Unknown(_) if prefix == "xlink" => "xlink:href".to_string(),
                _ => continue,
            },
            Some(_) => continue,
        };
        // Two prefixes for one namespace: the same attribute twice, once they're written out.
        if key == "xlink:href" && std::mem::replace(&mut linked, true) {
            return Err(MALFORMED);
        }
        let value = attribute
            .normalized_value(XmlVersion::Explicit1_0)
            .map_err(|_| SvgRefused("The SVG uses an entity it can't define here"))?;
        check_chars(&value)?;
        if attribute_is_safe(name, local, &value) {
            out.push_str(&format!(" {key}=\"{}\"", escape(value)));
        }
    }
    Ok(())
}

fn attribute_is_safe(element: &str, name: &str, value: &str) -> bool {
    let plain_name = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !plain_name || name.to_ascii_lowercase().starts_with("on") {
        return false;
    }
    if name.eq_ignore_ascii_case("href") {
        let value = value.trim().to_ascii_lowercase();
        return match element {
            "a" => {
                value.starts_with('#')
                    || value
                        .split_once(':')
                        .is_some_and(|(scheme, _)| matches!(scheme, "http" | "https" | "mailto"))
            }
            "image" | "feImage" => value.starts_with('#') || is_embedded_bitmap(&value),
            _ => value.starts_with('#'),
        };
    }
    // Any presentation attribute may hold a url().
    css_is_local(value)
}

fn is_embedded_bitmap(lowercase_url: &str) -> bool {
    ["png", "jpeg", "jpg", "gif", "webp"].iter().any(|kind| {
        lowercase_url
            .strip_prefix("data:image/")
            .and_then(|rest| rest.strip_prefix(kind))
            .is_some_and(|rest| rest.starts_with([';', ',']))
    })
}

/// True when `css` loads nothing from elsewhere: every `url()` is a part of this document, a
/// bitmap or a font inside it. A backslash can spell any of these words, so it is refused.
fn css_is_local(css: &str) -> bool {
    let css = css.to_ascii_lowercase();
    if [
        "\\",
        "@import",
        "image-set(",
        "expression(",
        "javascript:",
        "-moz-binding",
    ]
    .iter()
    .any(|bad| css.contains(bad))
    {
        return false;
    }
    css.split("url(").skip(1).all(|rest| {
        let url = rest
            .trim_start()
            .trim_start_matches(['"', '\''])
            .trim_start();
        url.starts_with('#')
            || is_embedded_bitmap(url)
            || [
                "data:font/",
                "data:application/font",
                "data:application/x-font",
            ]
            .iter()
            .any(|font| url.starts_with(font))
    })
}

/// XML has no way to write most control characters, so output that held one wouldn't parse.
fn check_chars(text: &str) -> Result<(), SvgRefused> {
    let bad = |c: char| {
        (c < ' ' && !matches!(c, '\t' | '\n' | '\r')) || matches!(c, '\u{fffe}' | '\u{ffff}')
    };
    if text.contains(bad) {
        return Err(MALFORMED);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn svg(body: &str) -> String {
        format!(r#"<svg xmlns="{SVG_NS}" xmlns:xlink="{XLINK_NS}" viewBox="0 0 9 9">{body}</svg>"#)
    }

    #[test]
    fn nothing_that_runs_survives() {
        for bad in [
            "<script>alert(1)</script>",
            "<script xlink:href='https://e.example/x.js'/>",
            "<s:script xmlns:s='http://www.w3.org/2000/svg'>alert(1)</s:script>",
            "<h:script xmlns:h='http://www.w3.org/1999/xhtml'>alert(1)</h:script>",
            "<foreignObject><iframe xmlns='http://www.w3.org/1999/xhtml' src='javascript:alert(1)'/></foreignObject>",
            "<set attributeName='href' to='javascript:alert(1)'/>",
            "<animate attributeName='href' values='javascript:alert(1)'/>",
            "<!-- alert(1) -->",
            "<?xml-stylesheet href='javascript:alert(1)'?>",
        ] {
            assert_eq!(build_clean_svg(&svg(bad)).unwrap(), svg(""), "{bad}");
        }
        for bad in [
            "onload='alert(1)'",
            "ONCLICK='alert(1)'",
            "href='javascript:alert(1)'",
            "href=' java&#10;script:alert(1)'",
            "href='&#106;avascript:alert(1)'",
            "xlink:href='data:text/html,x'",
            "xlink:href='data:image/svg+xml,x'",
            "xmlns:x='http://www.w3.org/1999/xlink' x:href='javascript:alert(1)'",
            "xmlns:ev='http://www.w3.org/2001/xml-events' ev:event='load'",
            "style='fill:url(https://e.example/x)'",
            r"style='fill:\75rl(https://e.example/x)'",
            "fill='url( \"//e.example/x\")'",
        ] {
            for element in ["a", "use", "image", "path"] {
                let dirty = svg(&format!("<{element} {bad}/>"));
                let clean = svg(&format!("<{element}/>"));
                assert_eq!(build_clean_svg(&dirty).unwrap(), clean, "{element} {bad}");
            }
        }
        for bad in [
            "@import 'https://e.example/x.css';",
            "a{fill:url(http://e.example/)}",
        ] {
            let dirty = svg(&format!("<style>{bad}</style>"));
            assert_eq!(build_clean_svg(&dirty).unwrap(), svg(""), "{bad}");
        }
        // Text stays text, whichever way it was written.
        assert_eq!(
            build_clean_svg(&svg("<text>&lt;script&gt;<![CDATA[<script>]]></text>")).unwrap(),
            svg("<text>&lt;script&gt;&lt;script&gt;</text>")
        );
    }

    /// What drawing programs write has to look the same afterwards: the sizes are made from it.
    #[test]
    fn an_ordinary_drawing_comes_through() {
        let body = concat!(
            "<style>.a&gt;.b{fill:#f00;clip-path:url(#c)}</style>",
            "<defs><linearGradient id=\"g\" gradientUnits=\"userSpaceOnUse\">",
            "<stop offset=\"0\" stop-color=\"red\"/></linearGradient></defs>",
            "<path class=\"a\" fill-rule=\"evenodd\" stroke-dasharray=\"1 2\" d=\"M0 0h9\" fill=\"url(#g)\"/>",
            "<use xlink:href=\"#g\"/><image href=\"data:image/png;base64,iVBORw0KGgo=\"/>",
            "<text xml:space=\"preserve\">caf\u{e9} &amp; <tspan>x</tspan></text>",
        );
        let exported = format!(
            "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<!DOCTYPE svg PUBLIC \
             \"-//W3C//DTD SVG 1.1//EN\" \"http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd\">\n{}",
            svg(body)
        );
        let clean = build_clean_svg(&exported).unwrap();
        assert_eq!(clean, svg(body));
        assert_eq!(
            build_clean_svg(&clean).unwrap(),
            clean,
            "a second pass changes nothing"
        );
    }

    #[test]
    fn a_missing_or_prefixed_namespace_is_written_out_plainly() {
        let expected = svg("<g/>");
        assert_eq!(
            build_clean_svg("<svg viewBox='0 0 9 9'><g/></svg>").unwrap(),
            expected
        );
        let prefixed = format!("<s:svg xmlns:s='{SVG_NS}' viewBox='0 0 9 9'><s:g/></s:svg>");
        assert_eq!(build_clean_svg(&prefixed).unwrap(), expected);
    }

    #[test]
    fn what_cannot_be_made_safe_is_refused() {
        for bad in [
            "",
            "not markup",
            "<html><body>x</body></html>",
            "<g/>",
            "<svg><g></svg>",
            "<svg><g>",
            "<svg/><svg/>",
            "<svg><text>&undefined;</text></svg>",
            "<svg><text>&#1;</text></svg>",
            "<!DOCTYPE svg [<!ENTITY x 'y'>]><svg id='&x;'/>",
            "<svg id='a' id='b'/>",
            "<svg xmlns:x='http://www.w3.org/1999/xlink' x:href='#a' xlink:href='#b'/>",
        ] {
            assert!(build_clean_svg(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn markup_is_recognised_by_its_first_bytes() {
        for markup in [
            &b"<svg/>"[..],
            b" \n<?xml ?>",
            b"\xEF\xBB\xBF<svg/>",
            b"\xFF\xFE<\0s\0",
        ] {
            assert!(starts_like_markup(markup), "{markup:?}");
        }
        for other in [
            &b"\xFF\xD8\xFF\xE0"[..],
            b"\x89PNG\r\n",
            b"GIF89a",
            b"RIFF",
            b"BM",
            b"",
        ] {
            assert!(!starts_like_markup(other), "{other:?}");
        }
    }
}
