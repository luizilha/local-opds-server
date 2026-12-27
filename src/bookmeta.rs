//! Extração de metadados e capas de e-books diretamente dos arquivos.
//!
//! Port fiel de `bookmeta.py`. Formatos suportados:
//!   - EPUB  (título, autores, tags, idioma e capa)
//!   - PDF   (título/autor via lopdf; capa gerada pelo servidor)
//!   - CBZ   (primeira imagem como capa)
//!   - FB2   (título, autores e capa)
//!   - MOBI/AZW3/KFX (metadados derivados do nome do arquivo)

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use base64::Engine;
use indexmap::IndexMap;
use regex::Regex;
use unicode_normalization::UnicodeNormalization;
use zip::ZipArchive;

pub const EBOOK_EXTENSIONS: &[&str] = &["epub", "pdf", "mobi", "azw3", "kfx", "cbz", "fb2"];

pub fn is_ebook_extension(ext: &str) -> bool {
    EBOOK_EXTENSIONS.contains(&ext)
}

pub fn mime_for_extension(ext: &str) -> &'static str {
    match ext.trim_start_matches('.').to_lowercase().as_str() {
        "epub" => "application/epub+zip",
        "pdf" => "application/pdf",
        "mobi" => "application/x-mobipocket-ebook",
        "azw3" => "application/vnd.amazon.mobi8-ebook",
        "kfx" => "application/x-amazon-ebok",
        "cbz" => "application/vnd.comicbook+zip",
        "fb2" => "application/x-fictionbook+xml",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "application/javascript; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "atom" => "application/atom+xml; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "opf" => "application/oebps-package+xml",
        _ => "application/octet-stream",
    }
}

const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "svg"];

fn is_image_extension(ext: &str) -> bool {
    IMAGE_EXTENSIONS.contains(&ext)
}

#[derive(Debug, Clone, Default)]
pub struct Metadata {
    pub title: String,
    pub authors: Vec<String>,
    pub tags: Vec<String>,
    pub language: Option<String>,
    pub has_cover: bool,
    pub cover_mime: Option<String>,
    pub cover: Option<Vec<u8>>,
}

/// Equivalente a `os.path.splitext(path)[1].lstrip(".").lower()`.
pub fn extension_of(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rfind('.') {
        Some(index) if index > 0 => name[index + 1..].to_lowercase(),
        _ => String::new(),
    }
}

/// Equivalente a `value.casefold()`. Para os alfabetos usados aqui,
/// `to_lowercase` cobre português/latim; fazemos também os casos especiais
/// mais comuns do Unicode.
pub fn casefold(value: &str) -> String {
    let lower = value.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    for ch in lower.chars() {
        match ch {
            'ß' => out.push_str("ss"),
            'æ' => out.push_str("æ"),
            'ſ' => out.push('s'),
            'ς' => out.push('σ'),
            'ﬀ' => out.push_str("ff"),
            'ﬁ' => out.push_str("fi"),
            'ﬂ' => out.push_str("fl"),
            'ﬃ' => out.push_str("ffi"),
            'ﬄ' => out.push_str("ffl"),
            _ => out.push(ch),
        }
    }
    out
}

/// Busca sem diferenciar maiúsculas ou acentos:
/// `unicodedata.normalize("NFKD", value.casefold())` removendo combining marks.
pub fn fold(value: &str) -> String {
    casefold(value)
        .nfkd()
        .filter(|ch| !unicode_normalization::char::is_combining_mark(*ch))
        .collect()
}

fn re_tags() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<[^>]+>").unwrap())
}

fn re_ws() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

fn re_author_split() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+&\s+|\s*;\s*|\s+/\s+").unwrap())
}

fn re_months() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:janeiro|fevereiro|março|marco|abril|maio|junho|julho|agosto|setembro|outubro|novembro|dezembro|january|february|march|april|may|june|july|august|september|october|november|december)\b",
        )
        .unwrap()
    })
}

fn re_volume() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(?:vol\.?|volume|v\.)?\s*\d+(?:\s*[/-]\s*\d+)?$").unwrap())
}

/// Remove tags residuais/entidades e normaliza espaços.
fn clean_text(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let without_tags = re_tags().replace_all(value, " ");
    let unescaped = html_escape::decode_html_entities(&without_tags);
    let collapsed = re_ws().replace_all(&unescaped, " ");
    collapsed.trim().to_string()
}

fn local_name(name: &str) -> String {
    name.rsplit('}').next().unwrap_or(name).to_lowercase()
}

fn normalize_authors(values: &[String]) -> Vec<String> {
    let mut authors: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for value in values {
        let value = clean_text(value);
        if value.is_empty() {
            continue;
        }
        for part in re_author_split().split(&value) {
            let mut part = clean_text(part);
            if part.is_empty() {
                continue;
            }
            let lower = part.to_lowercase();
            if lower == "unknown" || lower == "desconhecido" || lower == "autor desconhecido" {
                part = "Desconhecido".to_string();
            }
            let key = casefold(&part);
            if seen.insert(key) {
                authors.push(part);
            }
        }
    }

    if authors.is_empty() {
        authors.push("Desconhecido".to_string());
    }
    authors
}

fn normalize_tags(values: &[String]) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for value in values {
        let value = clean_text(value);
        if value.is_empty() {
            continue;
        }
        let key = casefold(&value);
        if seen.insert(key) {
            tags.push(value);
        }
    }
    tags
}

fn looks_like_author(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > 70 {
        return false;
    }
    let words: Vec<&str> = value.split_whitespace().collect();
    if words.len() > 8 {
        return false;
    }
    if re_months().is_match(value) {
        return false;
    }
    if re_volume().is_match(value) {
        return false;
    }
    if value.chars().count() <= 4 && value.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    true
}

/// Decodifica percent-encoding (UTF-8 com substituição, como urllib.parse.unquote).
pub fn percent_decode(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if plus_as_space && b == b'+' {
            out.push(b' ');
            i += 1;
        } else if b == b'%' && i + 2 < bytes.len() {
            let h1 = (bytes[i + 1] as char).to_digit(16);
            let h2 = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h1), Some(h2)) = (h1, h2) {
                out.push(((h1 << 4) | h2) as u8);
                i += 3;
                continue;
            }
            out.push(b);
            i += 1;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Equivalente a `urllib.parse.quote(value)` (safe='/').
pub fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        let safe = b.is_ascii_alphanumeric()
            || matches!(b, b'_' | b'.' | b'-' | b'~' | b'/');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn filename_metadata(path: &str) -> Metadata {
    let basename = path.rsplit('/').next().unwrap_or(path);
    let stem_raw = match basename.rfind('.') {
        Some(index) if index > 0 => &basename[..index],
        _ => basename,
    };
    let decoded = percent_decode(stem_raw, false).replace('_', " ");
    let stem = re_ws().replace_all(decoded.trim(), " ").trim().to_string();

    let mut title = stem.clone();
    let mut author: Option<String> = None;

    if let Some(index) = stem.rfind(" - ") {
        let left = stem[..index].trim();
        let right = stem[index + 3..].trim();
        if !left.is_empty() && looks_like_author(right) {
            title = left.to_string();
            author = Some(right.to_string());
        }
    }

    Metadata {
        title: if title.is_empty() {
            basename.to_string()
        } else {
            title
        },
        authors: vec![author.unwrap_or_else(|| "Desconhecido".to_string())],
        tags: Vec::new(),
        language: None,
        has_cover: false,
        cover_mime: None,
        cover: None,
    }
}

#[derive(Debug, Clone, Default)]
struct ManifestItem {
    href: String,
    media_type: String,
    properties: String,
}

#[derive(Debug, Clone, Default)]
struct ParsedOpf {
    title: String,
    creators: Vec<String>,
    subjects: Vec<String>,
    languages: Vec<String>,
    manifest: IndexMap<String, ManifestItem>,
    cover_id: Option<String>,
}

fn element_text(node: roxmltree::Node<'_, '_>) -> String {
    let text: String = node
        .descendants()
        .filter(|child| child.is_text())
        .filter_map(|child| child.text())
        .collect();
    clean_text(&text)
}

fn xml_find_all<'a, 'input>(
    root: roxmltree::Node<'a, 'input>,
    name: &str,
) -> Vec<roxmltree::Node<'a, 'input>> {
    root.descendants()
        .filter(|node| node.is_element() && local_name(node.tag_name().name()) == name)
        .collect()
}

fn parse_manifest_attributes(tag_text: &str) -> HashMap<String, String> {
    let chars: Vec<char> = tag_text.chars().collect();
    let mut attrs = HashMap::new();
    let is_name_char = |c: char| c.is_alphanumeric() || c == '_' || c == ':' || c == '-';
    let mut i = 0;
    while i < chars.len() {
        if !is_name_char(chars[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && is_name_char(chars[i]) {
            i += 1;
        }
        let name: String = chars[start..i].iter().collect();
        let mut j = i;
        while j < chars.len() && chars[j].is_whitespace() {
            j += 1;
        }
        if j < chars.len() && chars[j] == '=' {
            j += 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && (chars[j] == '"' || chars[j] == '\'') {
                let quote = chars[j];
                j += 1;
                let value_start = j;
                while j < chars.len() && chars[j] != quote {
                    j += 1;
                }
                if j < chars.len() {
                    let value: String = chars[value_start..j].iter().collect();
                    attrs.insert(name.to_lowercase(), value);
                    i = j + 1;
                    continue;
                }
            }
        }
    }
    attrs
}

fn parse_opf(opf_bytes: &[u8]) -> ParsedOpf {
    let text = String::from_utf8_lossy(opf_bytes);

    if let Ok(doc) = roxmltree::Document::parse(&text) {
        let root = doc.root_element();
        let mut parsed = ParsedOpf::default();

        for el in xml_find_all(root, "title") {
            let title = element_text(el);
            if !title.is_empty() {
                parsed.title = title;
                break;
            }
        }

        parsed.creators = xml_find_all(root, "creator").into_iter().map(element_text).collect();
        parsed.subjects = xml_find_all(root, "subject").into_iter().map(element_text).collect();
        parsed.languages = xml_find_all(root, "language").into_iter().map(element_text).collect();

        for el in xml_find_all(root, "item") {
            let item_id = el.attribute("id");
            let href = el.attribute("href");
            if let (Some(item_id), Some(href)) = (item_id, href) {
                parsed.manifest.insert(
                    item_id.to_string(),
                    ManifestItem {
                        href: href.to_string(),
                        media_type: el.attribute("media-type").unwrap_or("").to_string(),
                        properties: el.attribute("properties").unwrap_or("").to_string(),
                    },
                );
            }
        }

        for el in xml_find_all(root, "meta") {
            if el.attribute("name").map(|v| v.to_lowercase()).as_deref() == Some("cover") {
                parsed.cover_id = el.attribute("content").map(|v| v.to_string());
                break;
            }
        }

        return parsed;
    }

    // Fallback regex para XML inválido.
    let mut parsed = ParsedOpf::default();
    let first = |pattern: &Regex| -> String {
        pattern
            .captures(&text)
            .and_then(|caps| caps.get(1))
            .map(|m| clean_text(m.as_str()))
            .unwrap_or_default()
    };

    parsed.title = first(&Regex::new(r"(?is)<dc:title[^>]*>(.*?)</dc:title>").unwrap());
    let find_all = |pattern: &str| -> Vec<String> {
        Regex::new(pattern)
            .unwrap()
            .captures_iter(&text)
            .filter_map(|caps| caps.get(1))
            .map(|m| clean_text(m.as_str()))
            .collect()
    };
    parsed.creators = find_all(r"(?is)<dc:creator[^>]*>(.*?)</dc:creator>");
    parsed.subjects = find_all(r"(?is)<dc:subject[^>]*>(.*?)</dc:subject>");
    parsed.languages = find_all(r"(?is)<dc:language[^>]*>(.*?)</dc:language>");

    for m in Regex::new(r"(?is)<item\b[^>]*>").unwrap().find_iter(&text) {
        let attrs = parse_manifest_attributes(m.as_str());
        let item_id = attrs.get("id");
        let href = attrs.get("href");
        if let (Some(item_id), Some(href)) = (item_id, href) {
            parsed.manifest.insert(
                item_id.clone(),
                ManifestItem {
                    href: href.clone(),
                    media_type: attrs.get("media-type").cloned().unwrap_or_default(),
                    properties: attrs.get("properties").cloned().unwrap_or_default(),
                },
            );
        }
    }

    let cover_patterns = [
        r#"(?i)<meta\b[^>]*name=["']cover["'][^>]*content=["']([^"']+)["']"#,
        r#"(?i)<meta\b[^>]*content=["']([^"']+)["'][^>]*name=["']cover["']"#,
    ];
    for pattern in cover_patterns {
        if let Some(caps) = Regex::new(pattern).unwrap().captures(&text) {
            parsed.cover_id = caps.get(1).map(|m| m.as_str().to_string());
            break;
        }
    }

    parsed
}

fn resolve_epub_href(opf_path: &str, href: &str) -> String {
    let href = percent_decode(href.split('#').next().unwrap_or(""), false);
    let base = match opf_path.rfind('/') {
        Some(index) => &opf_path[..index],
        None => "",
    };
    let joined = if href.starts_with('/') {
        href.clone()
    } else if base.is_empty() {
        href.clone()
    } else {
        format!("{}/{}", base, href)
    };

    let absolute = joined.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for component in joined.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            if let Some(last) = stack.last() {
                if *last != ".." {
                    stack.pop();
                    continue;
                }
            }
            if !absolute {
                stack.push("..");
            }
        } else {
            stack.push(component);
        }
    }
    let mut resolved = if absolute {
        format!("/{}", stack.join("/"))
    } else if stack.is_empty() {
        ".".to_string()
    } else {
        stack.join("/")
    };
    while resolved.starts_with("../") {
        resolved = resolved[3..].to_string();
    }
    resolved.trim_start_matches('/').to_string()
}

fn find_cover_item(manifest: &IndexMap<String, ManifestItem>, cover_id: Option<&str>) -> Option<ManifestItem> {
    if let Some(cover_id) = cover_id {
        if let Some(item) = manifest.get(cover_id) {
            if item.media_type.starts_with("image/") {
                return Some(item.clone());
            }
        }
    }
    for item in manifest.values() {
        let has_property = item.properties.split_whitespace().any(|p| p == "cover-image");
        if has_property && item.media_type.starts_with("image/") {
            return Some(item.clone());
        }
    }
    for item in manifest.values() {
        if item.href.to_lowercase().contains("cover") && item.media_type.starts_with("image/") {
            return Some(item.clone());
        }
    }
    for item in manifest.values() {
        if item.media_type.starts_with("image/") {
            return Some(item.clone());
        }
    }
    None
}

fn zip_read(zf: &mut ZipArchive<File>, name: &str) -> Option<Vec<u8>> {
    let mut file = zf.by_name(name).ok()?;
    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer).ok()?;
    Some(buffer)
}

fn zip_names(zf: &ZipArchive<File>) -> Vec<String> {
    (0..zf.len())
        .filter_map(|index| zf.name_for_index(index).map(|name| name.to_string()))
        .collect()
}

fn extract_image_from_document(zf: &mut ZipArchive<File>, document_path: &str) -> Option<(Vec<u8>, String)> {
    let data = zip_read(zf, document_path)?;
    let text = String::from_utf8_lossy(&data);

    let img_re = Regex::new(r#"(?i)<img\b[^>]*\bsrc=["']([^"']+)["']"#).unwrap();
    let image_re = Regex::new(r#"(?i)<image\b[^>]*(?:xlink:)?href=["']([^"']+)["']"#).unwrap();
    let captures = img_re.captures(&text).or_else(|| image_re.captures(&text))?;
    let href = captures.get(1)?.as_str();

    let image_path = resolve_epub_href(document_path, href);
    let ext = extension_of(&image_path);
    if !is_image_extension(&ext) {
        return None;
    }
    let bytes = zip_read(zf, &image_path)?;
    Some((bytes, mime_for_extension(&ext).to_string()))
}

fn read_epub(path: &str, include_cover: bool) -> Metadata {
    let fallback = filename_metadata(path);

    let file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return fallback,
    };
    let mut zf = match ZipArchive::new(file) {
        Ok(zf) => zf,
        Err(_) => return fallback,
    };

    let mut opf_path: Option<String> = None;
    if let Some(container_bytes) = zip_read(&mut zf, "META-INF/container.xml") {
        let container = String::from_utf8_lossy(&container_bytes);
        let re = Regex::new(r#"(?i)full-path=["']([^"']+)["']"#).unwrap();
        if let Some(caps) = re.captures(&container) {
            opf_path = caps.get(1).map(|m| m.as_str().to_string());
        }
    }
    if opf_path.is_none() {
        opf_path = zip_names(&zf).into_iter().find(|name| name.to_lowercase().ends_with(".opf"));
    }
    let opf_path = match opf_path {
        Some(path) => path,
        None => return fallback,
    };

    let opf_bytes = match zip_read(&mut zf, &opf_path) {
        Some(bytes) => bytes,
        None => return fallback,
    };
    let parsed = parse_opf(&opf_bytes);

    let title = clean_text(&parsed.title);
    let title = if title.is_empty() {
        fallback.title.clone()
    } else {
        title
    };
    let authors = normalize_authors(&parsed.creators);
    let tags = normalize_tags(&parsed.subjects);
    let languages: Vec<String> = parsed
        .languages
        .iter()
        .map(|value| clean_text(value))
        .filter(|value| !value.is_empty())
        .collect();

    let mut cover_data: Option<Vec<u8>> = None;
    let mut cover_mime: Option<String> = None;

    if let Some(cover_item) = find_cover_item(&parsed.manifest, parsed.cover_id.as_deref()) {
        let cover_path = resolve_epub_href(&opf_path, &cover_item.href);
        if cover_item.media_type.starts_with("image/") {
            cover_mime = Some(cover_item.media_type.clone());
            if include_cover {
                cover_data = zip_read(&mut zf, &cover_path);
            }
        } else if let Some((data, mime)) = extract_image_from_document(&mut zf, &cover_path) {
            cover_mime = Some(mime);
            if include_cover {
                cover_data = Some(data);
            }
        }
    }

    Metadata {
        title,
        authors,
        tags,
        language: languages.into_iter().next(),
        has_cover: cover_mime.is_some(),
        cover_mime,
        cover: cover_data,
    }
}

fn decode_pdf_string(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|chunk| u16::from_be_bytes([chunk[0], chunk[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    bytes.iter().map(|&b| b as char).collect()
}

fn pdf_object_string(object: &lopdf::Object) -> Option<String> {
    match object {
        lopdf::Object::String(bytes, _) => Some(decode_pdf_string(bytes)),
        lopdf::Object::Name(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        _ => None,
    }
}

fn read_pdf(path: &str) -> Metadata {
    let mut metadata = filename_metadata(path);
    metadata.has_cover = false;
    metadata.cover_mime = None;

    if let Ok(doc) = lopdf::Document::load(path) {
        if let Ok(info_object) = doc.trailer.get(b"Info") {
            let dict = match info_object {
                lopdf::Object::Reference(id) => doc.get_dictionary(*id).ok(),
                lopdf::Object::Dictionary(dict) => Some(dict),
                _ => None,
            };
            if let Some(dict) = dict {
                let title = dict
                    .get(b"Title")
                    .ok()
                    .and_then(pdf_object_string)
                    .map(|value| clean_text(&value))
                    .unwrap_or_default();
                let author = dict
                    .get(b"Author")
                    .ok()
                    .and_then(pdf_object_string)
                    .map(|value| clean_text(&value))
                    .unwrap_or_default();
                if !title.is_empty() {
                    metadata.title = title;
                }
                if !author.is_empty() {
                    metadata.authors = normalize_authors(&[author]);
                }
            }
        }
    }
    metadata
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum NaturalPart {
    Number(u128),
    Text(String),
}

fn natural_key(value: &str) -> Vec<NaturalPart> {
    let mut parts = Vec::new();
    let chars: Vec<char> = value.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            let digits: String = chars[start..i].iter().collect();
            let number = digits.parse::<u128>().unwrap_or(u128::MAX);
            parts.push(NaturalPart::Number(number));
        } else {
            let start = i;
            while i < chars.len() && !chars[i].is_ascii_digit() {
                i += 1;
            }
            let text: String = chars[start..i].iter().collect();
            parts.push(NaturalPart::Text(text.to_lowercase()));
        }
    }
    parts
}

fn read_cbz(path: &str, include_cover: bool) -> Metadata {
    let mut metadata = filename_metadata(path);
    metadata.has_cover = false;
    metadata.cover_mime = None;

    let file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return metadata,
    };
    let mut zf = match ZipArchive::new(file) {
        Ok(zf) => zf,
        Err(_) => return metadata,
    };

    let mut images: Vec<String> = zip_names(&zf)
        .into_iter()
        .filter(|name| !name.ends_with('/') && is_image_extension(&extension_of(name)))
        .collect();
    images.sort_by(|a, b| natural_key(a).cmp(&natural_key(b)));

    if let Some(first) = images.first() {
        let ext = extension_of(first);
        metadata.has_cover = true;
        metadata.cover_mime = Some(mime_for_extension(&ext).to_string());
        if include_cover {
            metadata.cover = zip_read(&mut zf, first);
        }
    }
    metadata
}

fn read_fb2(path: &str, include_cover: bool) -> Metadata {
    let mut metadata = filename_metadata(path);
    metadata.has_cover = false;
    metadata.cover_mime = None;

    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return metadata,
    };
    let text = String::from_utf8_lossy(&bytes);
    let doc = match roxmltree::Document::parse(&text) {
        Ok(doc) => doc,
        Err(_) => return metadata,
    };
    let root = doc.root_element();

    let mut title = String::new();
    for el in xml_find_all(root, "book-title") {
        let value = element_text(el);
        if !value.is_empty() {
            title = value;
            break;
        }
    }

    let mut authors: Vec<String> = Vec::new();
    for author_el in xml_find_all(root, "author") {
        let mut parts: Vec<String> = Vec::new();
        for child in author_el.children().filter(|node| node.is_element()) {
            let name = local_name(child.tag_name().name());
            if matches!(name.as_str(), "first-name" | "middle-name" | "last-name" | "nickname") {
                let value = element_text(child);
                if !value.is_empty() {
                    parts.push(value);
                }
            }
        }
        if !parts.is_empty() {
            authors.push(parts.join(" "));
        }
    }

    let mut tags: Vec<String> = Vec::new();
    for el in xml_find_all(root, "genre") {
        let value = element_text(el);
        if !value.is_empty() {
            tags.push(value);
        }
    }

    let mut cover_href: Option<String> = None;
    for el in xml_find_all(root, "image") {
        for attribute in el.attributes() {
            if local_name(attribute.name()) == "href" {
                cover_href = Some(attribute.value().trim_start_matches('#').to_string());
                break;
            }
        }
        if cover_href.is_some() {
            break;
        }
    }

    let mut cover_data: Option<Vec<u8>> = None;
    let mut cover_mime: Option<String> = None;
    if let Some(href) = cover_href {
        for el in xml_find_all(root, "binary") {
            if el.attribute("id") == Some(href.as_str()) {
                let content_type = el.attribute("content-type").unwrap_or("");
                let mime = if content_type.is_empty() {
                    "image/jpeg".to_string()
                } else {
                    content_type.to_string()
                };
                cover_mime = Some(mime);
                if include_cover {
                    let raw: String = el
                        .descendants()
                        .filter(|child| child.is_text())
                        .filter_map(|child| child.text())
                        .collect::<String>();
                    let cleaned: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
                    let cleaned: String = cleaned
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
                        .collect();
                    if let Ok(data) = base64::engine::general_purpose::STANDARD.decode(cleaned.as_bytes()) {
                        cover_data = Some(data);
                    }
                }
                break;
            }
        }
    }

    Metadata {
        title: if title.is_empty() {
            metadata.title
        } else {
            title
        },
        authors: normalize_authors(&authors),
        tags: normalize_tags(&tags),
        language: None,
        has_cover: cover_mime.is_some(),
        cover_mime,
        cover: cover_data,
    }
}

pub fn read_metadata(path: &str) -> Metadata {
    let ext = extension_of(path);
    match ext.as_str() {
        "epub" => read_epub(path, false),
        "pdf" => read_pdf(path),
        "cbz" => read_cbz(path, false),
        "fb2" => read_fb2(path, false),
        _ => {
            let mut metadata = filename_metadata(path);
            metadata.has_cover = false;
            metadata.cover_mime = None;
            metadata
        }
    }
}

pub fn read_cover(path: &str) -> Option<(Vec<u8>, String)> {
    let ext = extension_of(path);
    let metadata = match ext.as_str() {
        "epub" => read_epub(path, true),
        "cbz" => read_cbz(path, true),
        "fb2" => read_fb2(path, true),
        _ => return None,
    };
    let data = metadata.cover?;
    let mime = metadata.cover_mime.unwrap_or_else(|| "image/jpeg".to_string());
    Some((data, mime))
}

/// Usado para normalizar caminhos relativos com separador '/'.
pub fn relative_path_string(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}
