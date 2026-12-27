//! Servidor OPDS local independente do Calibre (port Rust).
//!
//! A biblioteca é uma pasta comum: qualquer EPUB/PDF/MOBI/AZW3/KFX/CBZ/FB2 que
//! aparecer nela (inclusive em subpastas) é indexado automaticamente em poucos
//! segundos e passa a aparecer no catálogo OPDS e na interface web.

mod bookmeta;

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use chrono::{DateTime, Local, Utc};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value;
use sha1::{Digest, Sha1};
use uuid::Uuid;

use bookmeta::{
    casefold, extension_of, fold, is_ebook_extension, mime_for_extension, quote, read_cover,
    read_metadata, relative_path_string,
};

const IGNORED_DIRS: &[&str] = &["@eaDir", "__MACOSX", "$RECYCLE.BIN", "System Volume Information"];
const METADATA_FILE: &str = ".opds-metadata.json";

// ------------------------------------------------------------------ helpers

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn format_iso(dt: DateTime<Utc>) -> String {
    let base = dt.format("%Y-%m-%dT%H:%M:%S");
    let micros = dt.timestamp_subsec_micros();
    if micros == 0 {
        format!("{}+00:00", base)
    } else {
        format!("{}.{:06}+00:00", base, micros)
    }
}

fn utc_now() -> String {
    format_iso(Utc::now())
}

fn round_div_ties_even(num: u128, den: u128) -> u128 {
    let quotient = num / den;
    let remainder = num % den;
    let twice = remainder * 2;
    if twice > den || (twice == den && quotient % 2 == 1) {
        quotient + 1
    } else {
        quotient
    }
}

/// Converte nanossegundos em segundos como double, arredondando exatamente
/// como `int / int` do Python (IEEE 754, nearest-even).
fn nanos_to_seconds_f64(nanos: u64) -> f64 {
    let guess = nanos as f64 / 1_000_000_000.0;
    if guess == 0.0 {
        return 0.0;
    }
    let raw_exp = ((guess.to_bits() >> 52) & 0x7ff) as i32;
    let exp = raw_exp - 1023;
    if (0..=52).contains(&exp) {
        let shift = (52 - exp) as u32;
        let numerator = (nanos as u128) << shift;
        let k = round_div_ties_even(numerator, 1_000_000_000);
        let k_float = k as f64;
        if shift == 0 {
            k_float
        } else {
            k_float / 2f64.powi(shift as i32)
        }
    } else {
        guess
    }
}

fn iso_from_timestamp_nanos(nanos: u64) -> String {
    // Python faz datetime.fromtimestamp(mtime_ns / 1_000_000_000): primeiro
    // calcula o double em segundos, separa a parte fracionária e arredonda o
    // microssegundo (ties-to-even). Replicamos para o timestamp bater.
    let seconds_float = nanos_to_seconds_f64(nanos);
    let mut seconds = seconds_float.floor() as i64;
    let frac = seconds_float - seconds as f64;
    let mut micros = (frac * 1_000_000.0).round_ties_even() as i64;
    if micros >= 1_000_000 {
        micros -= 1_000_000;
        seconds += 1;
    }
    match DateTime::<Utc>::from_timestamp(seconds, (micros.max(0) as u32) * 1000) {
        Some(dt) => format_iso(dt),
        None => format_iso(Utc::now()),
    }
}

fn sha1_hex(data: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(data);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(40);
    for byte in digest {
        out.push_str(&format!("{:02x}", byte));
    }
    out
}

fn make_book_id(relative_path: &str) -> String {
    sha1_hex(relative_path.as_bytes())[..12].to_string()
}

fn make_term_id(kind: &str, name: &str) -> String {
    sha1_hex(format!("{}:{}", kind, casefold(name)).as_bytes())[..12].to_string()
}

fn human_size(size: u64) -> String {
    let units = ["B", "KB", "MB", "GB"];
    let mut value = size as f64;
    for (index, unit) in units.iter().enumerate() {
        if value < 1024.0 || index == units.len() - 1 {
            if *unit == "B" {
                return format!("{:.0} {}", value, unit);
            }
            return format!("{:.1} {}", value, unit);
        }
        value /= 1024.0;
    }
    format!("{} B", size)
}

fn file_stem(name: &str) -> String {
    match name.rfind('.') {
        Some(index) if index > 0 => name[..index].to_string(),
        _ => name.to_string(),
    }
}

fn basename(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

// ------------------------------------------------------------------ index

#[derive(Debug, Clone, Serialize)]
struct PublicBook {
    id: String,
    title: String,
    authors: Vec<String>,
    tags: Vec<String>,
    language: Option<String>,
    formats: IndexMap<String, String>,
    path: String,
    has_cover: bool,
    cover_mime: Option<String>,
    uuid: String,
    last_modified: String,
    size: u64,
}

#[derive(Debug, Clone)]
struct Book {
    public: PublicBook,
    signature: (u64, u64),
}

#[derive(Debug, Clone, Serialize)]
struct Term {
    id: String,
    name: String,
    book_count: usize,
}

#[derive(Debug, Serialize)]
struct Stats {
    books_count: usize,
    authors_count: usize,
    tags_count: usize,
}

struct State {
    books: IndexMap<String, Book>,
    pending: HashMap<String, (u64, u64)>,
    cover_cache: IndexMap<String, (Vec<u8>, String)>,
    cover_cache_bytes: usize,
    sidecar: HashMap<String, Value>,
    sidecar_mtime_ns: Option<u64>,
}

struct LibraryIndex {
    root: PathBuf,
    sidecar_path: PathBuf,
    interval: f64,
    cover_cache_limit: usize,
    state: Mutex<State>,
    stop: AtomicBool,
}

impl LibraryIndex {
    fn new(root: PathBuf, interval: f64, cover_cache_limit: usize) -> Self {
        let interval = interval.max(1.0);
        let sidecar_path = root.join(METADATA_FILE);
        let index = Self {
            root,
            sidecar_path,
            interval,
            cover_cache_limit,
            state: Mutex::new(State {
                books: IndexMap::new(),
                pending: HashMap::new(),
                cover_cache: IndexMap::new(),
                cover_cache_bytes: 0,
                sidecar: HashMap::new(),
                sidecar_mtime_ns: None,
            }),
            stop: AtomicBool::new(false),
        };
        {
            let mut state = lock(&index.state);
            index.load_sidecar(&mut state, true);
        }
        index
    }

    fn load_sidecar(&self, state: &mut State, force: bool) {
        let stat = match fs::metadata(&self.sidecar_path) {
            Ok(stat) => stat,
            Err(_) => {
                if force || state.sidecar_mtime_ns.is_some() {
                    state.sidecar = HashMap::new();
                    state.sidecar_mtime_ns = None;
                }
                return;
            }
        };
        let mtime_ns = stat
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0);

        if !force && state.sidecar_mtime_ns == Some(mtime_ns) {
            return;
        }

        match fs::read_to_string(&self.sidecar_path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        {
            Some(Value::Object(map)) => {
                state.sidecar = map.into_iter().collect();
                state.sidecar_mtime_ns = Some(mtime_ns);
                println!("[sidecar] {} metadado(s) carregado(s)", state.sidecar.len());
            }
            other => {
                let reason = match other {
                    None => "arquivo inválido ou ilegível".to_string(),
                    Some(_) => "JSON não é um objeto".to_string(),
                };
                eprintln!("[sidecar] ignorado ({})", reason);
                state.sidecar = HashMap::new();
                state.sidecar_mtime_ns = Some(mtime_ns);
            }
        }
    }

    fn apply_sidecar(
        state: &State,
        relative: &str,
        signature: (u64, u64),
        metadata: Option<bookmeta::Metadata>,
    ) -> Option<bookmeta::Metadata> {
        let Some(override_value) = state.sidecar.get(relative) else {
            return metadata;
        };
        let Some(override_object) = override_value.as_object() else {
            return metadata;
        };

        let size_matches = override_object.get("size").and_then(Value::as_u64) == Some(signature.1);
        let mtime_matches = override_object.get("mtime_ns").and_then(Value::as_u64) == Some(signature.0);
        if !size_matches || !mtime_matches {
            return metadata;
        }

        let mut metadata = metadata.unwrap_or_default();

        if let Some(title) = override_object.get("title").and_then(Value::as_str) {
            if !title.is_empty() {
                metadata.title = title.to_string();
            }
        }
        if let Some(authors) = override_object.get("authors").and_then(Value::as_array) {
            if !authors.is_empty() {
                metadata.authors = authors
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|value| value.to_string())
                    .collect();
            }
        }
        if let Some(tags) = override_object.get("tags").and_then(Value::as_array) {
            metadata.tags = tags
                .iter()
                .filter_map(Value::as_str)
                .map(|value| value.to_string())
                .collect();
        }
        Some(metadata)
    }

    fn start(self: &Arc<Self>) {
        self.scan_once(true);
        let index = Arc::clone(self);
        thread::spawn(move || {
            while !index.stop.load(Ordering::Relaxed) {
                // Equivale a self._stop.wait(self.interval)
                let mut waited = 0.0f64;
                let step = 0.1f64.min(index.interval);
                while waited < index.interval {
                    if index.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let sleep = step.min(index.interval - waited);
                    thread::sleep(Duration::from_secs_f64(sleep));
                    waited += sleep;
                }
                if index.stop.load(Ordering::Relaxed) {
                    break;
                }
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| index.scan_once(false)));
                if result.is_err() {
                    eprintln!("[scanner] erro: panic durante a varredura");
                }
            }
        });
    }

    #[allow(dead_code)]
    fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    fn walk(&self) -> IndexMap<String, (u64, u64)> {
        let mut found = IndexMap::new();
        self.walk_dir(&self.root, &mut found);
        found
    }

    fn walk_dir(&self, dir: &Path, found: &mut IndexMap<String, (u64, u64)>) {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => return,
        };

        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut files: Vec<PathBuf> = Vec::new();

        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            if metadata.is_dir() {
                if !name.starts_with('.') && !IGNORED_DIRS.contains(&name.as_str()) {
                    dirs.push(path);
                }
            } else if metadata.is_file() {
                if !name.starts_with('.') && is_ebook_extension(&extension_of(&name)) {
                    files.push(path);
                }
            }
        }

        dirs.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

        for path in files {
            let full_path = path.to_string_lossy();
            let stat = match fs::metadata(&path) {
                Ok(stat) => stat,
                Err(_) => continue,
            };
            if !stat.is_file() {
                continue;
            }
            let relative = relative_path_string(&path, &self.root);
            let _ = full_path;
            let mtime_ns = stat
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos() as u64)
                .unwrap_or(0);
            found.insert(relative, (mtime_ns, stat.len()));
        }

        for path in dirs {
            self.walk_dir(&path, found);
        }
    }

    fn remove_cover(&self, state: &mut State, book_id: &str) {
        if let Some((old_data, _)) = state.cover_cache.shift_remove(book_id) {
            state.cover_cache_bytes = state.cover_cache_bytes.saturating_sub(old_data.len());
        }
    }

    fn scan_once(&self, initial: bool) {
        {
            let mut state = lock(&self.state);
            self.load_sidecar(&mut state, false);
        }
        let found = self.walk();
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(0.0);

        let mut state = lock(&self.state);
        let known_paths: Vec<String> = state.books.keys().cloned().collect();
        let mut removed = 0usize;

        for relative in &known_paths {
            if !found.contains_key(relative) {
                if let Some(book) = state.books.shift_remove(relative) {
                    let book_id = book.public.id.clone();
                    drop(book);
                    self.remove_cover(&mut state, &book_id);
                    removed += 1;
                }
                state.pending.remove(relative);
            }
        }

        let mut added = 0usize;
        let mut updated = 0usize;

        let found_entries: Vec<(String, (u64, u64))> = found.into_iter().collect();
        for (relative, signature) in found_entries {
            if let Some(existing) = state.books.get(&relative) {
                if existing.signature == signature {
                    continue;
                }
            }

            let previous_signature = state.pending.get(&relative).copied();
            if previous_signature != Some(signature) {
                state.pending.insert(relative.clone(), signature);
                let file_age = now_secs - (signature.0 as f64 / 1_000_000_000.0);
                if !initial && file_age < self.interval * 2.0 {
                    continue;
                }
            } else {
                state.pending.remove(&relative);
            }

            let full_path = self.root.join(&relative);
            let full_path_str = full_path.to_string_lossy().into_owned();
            let metadata = match std::panic::catch_unwind(|| read_metadata(&full_path_str)) {
                Ok(metadata) => Some(metadata),
                Err(_) => {
                    eprintln!("[scanner] falha ao ler {}: erro ao extrair metadados", relative);
                    None
                }
            };

            let metadata = Self::apply_sidecar(&state, &relative, signature, metadata);
            let Some(metadata) = metadata else {
                continue;
            };

            let ext = extension_of(&relative);
            let book_id = make_book_id(&relative);
            let file_name = basename(&relative);
            let title = if metadata.title.trim().is_empty() {
                file_stem(&file_name)
            } else {
                metadata.title.clone()
            };
            let authors = if metadata.authors.is_empty() {
                vec!["Desconhecido".to_string()]
            } else {
                metadata.authors.clone()
            };
            let mut formats = IndexMap::new();
            formats.insert(ext.to_uppercase(), file_name);

            let public = PublicBook {
                id: book_id.clone(),
                title,
                authors,
                tags: metadata.tags.clone(),
                language: metadata.language.clone(),
                formats,
                path: relative.clone(),
                has_cover: metadata.has_cover,
                cover_mime: metadata.cover_mime.clone(),
                uuid: Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("opds-book:{}", relative).as_bytes())
                    .to_string(),
                last_modified: iso_from_timestamp_nanos(signature.0),
                size: signature.1,
            };

            let existing = state.books.get(&relative).is_some();
            let added_title = public.title.clone();
            state.books.insert(relative.clone(), Book { public, signature });
            self.remove_cover(&mut state, &book_id);

            if existing {
                updated += 1;
            } else {
                added += 1;
                println!("[scanner] + {} ({})", added_title, ext.to_uppercase());
            }
        }

        if removed > 0 {
            println!("[scanner] - {} arquivo(s) removido(s)", removed);
        }
        if added > 0 || updated > 0 || removed > 0 {
            println!(
                "[scanner] biblioteca: {} livro(s) (+{} novos, {} atualizados, -{} removidos)",
                state.books.len(),
                added,
                updated,
                removed
            );
        }
    }

    fn books(
        &self,
        author_id: Option<&str>,
        tag_id: Option<&str>,
        query: Option<&str>,
    ) -> Vec<PublicBook> {
        let mut books: Vec<PublicBook> = {
            let state = lock(&self.state);
            state.books.values().map(|book| book.public.clone()).collect()
        };

        if let Some(author_id) = author_id.filter(|value| !value.is_empty()) {
            books.retain(|book| {
                book.authors
                    .iter()
                    .any(|author| make_term_id("author", author) == author_id)
            });
        }
        if let Some(tag_id) = tag_id.filter(|value| !value.is_empty()) {
            books.retain(|book| {
                book.tags
                    .iter()
                    .any(|tag| make_term_id("tag", tag) == tag_id)
            });
        }
        if let Some(query) = query.filter(|value| !value.is_empty()) {
            let needle = fold(query);
            books.retain(|book| {
                fold(&book.title).contains(&needle)
                    || book.authors.iter().any(|author| fold(author).contains(&needle))
                    || book.tags.iter().any(|tag| fold(tag).contains(&needle))
            });
        }

        books.sort_by(|a, b| fold(&a.title).cmp(&fold(&b.title)));
        books
    }

    fn recent(&self, limit: usize) -> Vec<PublicBook> {
        let mut books: Vec<PublicBook> = {
            let state = lock(&self.state);
            state.books.values().map(|book| book.public.clone()).collect()
        };
        books.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
        books.truncate(limit);
        books
    }

    fn authors(&self) -> Vec<Term> {
        let mut counts: IndexMap<String, (usize, String)> = IndexMap::new();
        {
            let state = lock(&self.state);
            for book in state.books.values() {
                for author in &book.public.authors {
                    let key = casefold(author);
                    let entry = counts
                        .entry(key)
                        .or_insert_with(|| (0, author.clone()));
                    entry.0 += 1;
                }
            }
        }
        let mut terms: Vec<Term> = counts
            .into_values()
            .map(|(count, name)| Term {
                id: make_term_id("author", &name),
                name,
                book_count: count,
            })
            .collect();
        terms.sort_by(|a, b| fold(&a.name).cmp(&fold(&b.name)));
        terms
    }

    fn tags(&self) -> Vec<Term> {
        let mut counts: IndexMap<String, (usize, String)> = IndexMap::new();
        {
            let state = lock(&self.state);
            for book in state.books.values() {
                for tag in &book.public.tags {
                    let key = casefold(tag);
                    let entry = counts.entry(key).or_insert_with(|| (0, tag.clone()));
                    entry.0 += 1;
                }
            }
        }
        let mut terms: Vec<Term> = counts
            .into_values()
            .map(|(count, name)| Term {
                id: make_term_id("tag", &name),
                name,
                book_count: count,
            })
            .collect();
        terms.sort_by(|a, b| fold(&a.name).cmp(&fold(&b.name)));
        terms
    }

    fn get(&self, book_id: &str) -> Option<PublicBook> {
        let state = lock(&self.state);
        state
            .books
            .values()
            .find(|book| book.public.id == book_id)
            .map(|book| book.public.clone())
    }

    fn get_path(&self, book_id: &str) -> Option<PathBuf> {
        let state = lock(&self.state);
        state
            .books
            .values()
            .find(|book| book.public.id == book_id)
            .map(|book| self.root.join(&book.public.path))
    }

    fn get_cover(&self, book_id: &str) -> Option<(Vec<u8>, String)> {
        {
            let mut state = lock(&self.state);
            if let Some(entry) = state.cover_cache.shift_remove(book_id) {
                let cloned = entry.clone();
                state.cover_cache.insert(book_id.to_string(), entry);
                return Some(cloned);
            }
        }

        let path = self.get_path(book_id)?;
        let path_str = path.to_string_lossy().into_owned();
        let cover = match std::panic::catch_unwind(|| read_cover(&path_str)) {
            Ok(cover) => cover,
            Err(_) => {
                eprintln!("[cover] falha em {}: erro ao extrair capa", path_str);
                None
            }
        };
        let (data, mime) = cover?;

        {
            let mut state = lock(&self.state);
            if let Some((old_data, _)) = state.cover_cache.shift_remove(book_id) {
                state.cover_cache_bytes = state.cover_cache_bytes.saturating_sub(old_data.len());
            }
            state.cover_cache_bytes += data.len();
            state
                .cover_cache
                .insert(book_id.to_string(), (data.clone(), mime.clone()));
            while state.cover_cache_bytes > self.cover_cache_limit && !state.cover_cache.is_empty() {
                if let Some((_, (old_data, _))) = state.cover_cache.shift_remove_index(0) {
                    state.cover_cache_bytes = state.cover_cache_bytes.saturating_sub(old_data.len());
                }
            }
        }

        Some((data, mime))
    }

    fn count(&self) -> usize {
        lock(&self.state).books.len()
    }

    fn stats(&self) -> Stats {
        let state = lock(&self.state);
        let mut authors: HashSet<String> = HashSet::new();
        let mut tags: HashSet<String> = HashSet::new();
        for book in state.books.values() {
            for author in &book.public.authors {
                authors.insert(casefold(author));
            }
            for tag in &book.public.tags {
                tags.insert(casefold(tag));
            }
        }
        Stats {
            books_count: state.books.len(),
            authors_count: authors.len(),
            tags_count: tags.len(),
        }
    }
}

// ------------------------------------------------------------------ OPDS helpers

fn xml_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn xml_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn build_xml_feed(
    title: &str,
    feed_id: &str,
    path_self: &str,
    entries: Option<&[String]>,
    parent_path: Option<&str>,
    search_link: bool,
    base_url: &str,
) -> String {
    let now = utc_now();
    let mut xml: Vec<String> = vec![
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>".to_string(),
        "<feed xmlns=\"http://www.w3.org/2005/Atom\" xmlns:opds=\"http://opds-spec.org/2010/catalog\" xmlns:dc=\"http://purl.org/dc/terms/\">".to_string(),
        format!("  <id>urn:uuid:{}</id>", xml_escape(feed_id)),
        format!("  <title>{}</title>", xml_escape(title)),
        format!("  <updated>{}</updated>", now),
        "  <author><name>Biblioteca OPDS Local</name></author>".to_string(),
        format!(
            "  <link rel=\"self\" href=\"{}\" type=\"{}\"/>",
            xml_attr(&format!("{}{}", base_url, path_self)),
            mime_for_extension("atom")
        ),
        format!(
            "  <link rel=\"start\" href=\"{}\" type=\"{}\"/>",
            xml_attr(&format!("{}/opds", base_url)),
            mime_for_extension("atom")
        ),
    ];

    if let Some(parent_path) = parent_path {
        xml.push(format!(
            "  <link rel=\"up\" href=\"{}\" type=\"{}\"/>",
            xml_attr(&format!("{}{}", base_url, parent_path)),
            mime_for_extension("atom")
        ));
    }
    if search_link {
        xml.push(format!(
            "  <link rel=\"search\" href=\"{}\" type=\"application/opensearchdescription+xml\" title=\"Buscar livros\"/>",
            xml_attr(&format!("{}/opds/search.xml", base_url))
        ));
    }

    if let Some(entries) = entries {
        xml.extend(entries.iter().cloned());
    }

    xml.push("</feed>".to_string());
    xml.join("\n")
}

fn make_navigation_entry(
    title: &str,
    identifier: &str,
    summary: &str,
    target_path: &str,
    base_url: &str,
) -> String {
    let now = utc_now();
    format!(
        "  <entry>\n    <title>{}</title>\n    <id>urn:opds:{}</id>\n    <updated>{}</updated>\n    <content type=\"text\">{}</content>\n    <link rel=\"subsection\" href=\"{}\" type=\"{}\"/>\n  </entry>",
        xml_escape(title),
        xml_escape(identifier),
        now,
        xml_escape(summary),
        xml_attr(&format!("{}{}", base_url, target_path)),
        mime_for_extension("atom")
    )
}

fn make_book_entry(book: &PublicBook, base_url: &str) -> String {
    let now = utc_now();
    let authors_xml = book
        .authors
        .iter()
        .map(|author| format!("    <author><name>{}</name></author>", xml_escape(author)))
        .collect::<Vec<_>>()
        .join("\n");

    let fmt = book.formats.keys().next().cloned().unwrap_or_default();
    let mime = mime_for_extension(&fmt);
    let mut summary_parts = vec![format!("{} · {}", fmt, human_size(book.size))];
    if !book.tags.is_empty() {
        let tags: Vec<&str> = book.tags.iter().take(8).map(|tag| tag.as_str()).collect();
        summary_parts.push(format!("Tags: {}", tags.join(", ")));
    }
    let summary = summary_parts.join(" · ");

    let cover_type = book
        .cover_mime
        .clone()
        .unwrap_or_else(|| "image/svg+xml".to_string());
    let cover_url = format!("{}/cover/{}", base_url, book.id);
    let acquisition_url = format!("{}/book/{}/{}", base_url, book.id, fmt.to_lowercase());

    let categories = book
        .tags
        .iter()
        .take(12)
        .map(|tag| format!("    <category term=\"{}\" label=\"{}\"/>", xml_attr(tag), xml_attr(tag)))
        .collect::<Vec<_>>()
        .join("\n");

    let language_xml = match &book.language {
        Some(language) => format!("    <dc:language>{}</dc:language>\n", xml_escape(language)),
        None => String::new(),
    };

    format!(
        "  <entry>\n    <title>{}</title>\n    <id>urn:uuid:{}</id>\n    <updated>{}</updated>\n{}\n{}    <content type=\"text\">{}</content>\n{}\n    <link rel=\"http://opds-spec.org/image\" href=\"{}\" type=\"{}\"/>\n    <link rel=\"http://opds-spec.org/image/thumbnail\" href=\"{}\" type=\"{}\"/>\n    <link rel=\"http://opds-spec.org/acquisition\" href=\"{}\" type=\"{}\" title=\"Baixar {}\"/>\n  </entry>",
        xml_escape(&book.title),
        book.uuid,
        now,
        authors_xml,
        language_xml,
        xml_escape(&summary),
        categories,
        xml_attr(&cover_url),
        xml_attr(&cover_type),
        xml_attr(&cover_url),
        xml_attr(&cover_type),
        xml_attr(&acquisition_url),
        xml_attr(mime),
        xml_attr(&fmt)
    )
}

fn wrap_text(text: &str, width: usize, max_lines: usize) -> Vec<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();

    for word in &words {
        let candidate = if current.is_empty() {
            word.to_string()
        } else {
            format!("{} {}", current, word)
        };
        if candidate.chars().count() <= width {
            current = candidate;
            continue;
        }
        if !current.is_empty() {
            lines.push(current.clone());
        }
        current = word.to_string();
        if lines.len() >= max_lines {
            break;
        }
    }

    if !current.is_empty() && lines.len() < max_lines {
        lines.push(current);
    }
    if lines.len() > max_lines {
        lines.truncate(max_lines);
    }

    if lines.len() == max_lines && !words.is_empty() {
        let original = words.join(" ");
        let joined = lines.join(" ");
        if joined.chars().count() < original.chars().count() {
            let last = lines.last().cloned().unwrap_or_default();
            let truncated: String = last.chars().take(width.saturating_sub(1)).collect();
            let new_last = format!("{}…", truncated.trim_end());
            if let Some(last_slot) = lines.last_mut() {
                *last_slot = new_last;
            }
        }
    }

    if lines.is_empty() {
        lines.push(text.chars().take(width).collect());
    }
    lines
}

fn get_svg_cover(title: &str, author: &str) -> Vec<u8> {
    let title_lines = wrap_text(title, 22, 4);
    let author_lines = wrap_text(author, 26, 2);

    let title_svg: String = title_lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            format!(
                "<tspan x=\"128\" dy=\"{}\">{}</tspan>",
                if index == 0 { 0 } else { 26 },
                xml_escape(line)
            )
        })
        .collect();
    let author_svg: String = author_lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            format!(
                "<tspan x=\"128\" dy=\"{}\">{}</tspan>",
                if index == 0 { 0 } else { 20 },
                xml_escape(line)
            )
        })
        .collect();

    let title_y = 150i32 - (title_lines.len().saturating_sub(1) as i32) * 13;
    let author_y = 260;

    let svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"240\" height=\"340\" viewBox=\"0 0 240 340\">\n  <defs>\n    <linearGradient id=\"grad\" x1=\"0%\" y1=\"0%\" x2=\"100%\" y2=\"100%\">\n      <stop offset=\"0%\" style=\"stop-color:#3b82f6;stop-opacity:1\"/>\n      <stop offset=\"100%\" style=\"stop-color:#1e3a8a;stop-opacity:1\"/>\n    </linearGradient>\n  </defs>\n  <rect width=\"240\" height=\"340\" rx=\"10\" fill=\"url(#grad)\"/>\n  <rect x=\"10\" y=\"10\" width=\"220\" height=\"320\" rx=\"8\" fill=\"none\" stroke=\"rgba(255,255,255,0.15)\" stroke-width=\"2\"/>\n  <rect x=\"0\" y=\"0\" width=\"16\" height=\"340\" fill=\"rgba(0,0,0,0.2)\"/>\n  <line x1=\"16\" y1=\"0\" x2=\"16\" y2=\"340\" stroke=\"rgba(255,255,255,0.1)\" stroke-width=\"1\"/>\n  <text x=\"128\" y=\"{}\" fill=\"#ffffff\" font-size=\"17\" font-family=\"sans-serif\" text-anchor=\"middle\" font-weight=\"bold\">{}</text>\n  <circle cx=\"128\" cy=\"215\" r=\"15\" fill=\"none\" stroke=\"rgba(255,255,255,0.2)\" stroke-width=\"2\"/>\n  <polygon points=\"125,208 135,215 125,222\" fill=\"rgba(255,255,255,0.4)\"/>\n  <text x=\"128\" y=\"{}\" fill=\"#93c5fd\" font-size=\"13\" font-family=\"sans-serif\" text-anchor=\"middle\" font-style=\"italic\">{}</text>\n</svg>",
        title_y, title_svg, author_y, author_svg
    );
    svg.into_bytes()
}

// ------------------------------------------------------------------ HTTP

struct Config {
    port: u16,
    web_dir: PathBuf,
    username: String,
    password: String,
    auth_enabled: bool,
}

struct Request {
    method: String,
    target: String,
    version: String,
    headers: HashMap<String, String>,
    client_ip: String,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|value| value.as_str())
    }
}

enum Body {
    Bytes(Vec<u8>),
    FileRange { file: File, len: u64 },
    Empty,
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Body,
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        416 => "Range Not Satisfiable",
        500 => "Internal Server Error",
        501 => "Unsupported method",
        _ => "OK",
    }
}

fn response_bytes(status: u16, headers: Vec<(String, String)>, body: Vec<u8>) -> Response {
    Response {
        status,
        headers,
        body: Body::Bytes(body),
    }
}

fn send_head(status: u16, content_type: &str, length: usize) -> Response {
    Response {
        status,
        headers: vec![
            ("Content-Type".to_string(), content_type.to_string()),
            ("Content-Length".to_string(), length.to_string()),
        ],
        body: Body::Empty,
    }
}

fn send_bytes(data: Vec<u8>, mime: &str, cache_seconds: Option<u64>) -> Response {
    let mut headers = vec![
        ("Content-Type".to_string(), mime.to_string()),
        ("Content-Length".to_string(), data.len().to_string()),
    ];
    if let Some(seconds) = cache_seconds {
        headers.push((
            "Cache-Control".to_string(),
            format!("public, max-age={}", seconds),
        ));
    }
    response_bytes(200, headers, data)
}

fn send_xml(feed: String) -> Response {
    let data = feed.into_bytes();
    let headers = vec![
        ("Content-Type".to_string(), mime_for_extension("atom").to_string()),
        ("Content-Length".to_string(), data.len().to_string()),
        (
            "Cache-Control".to_string(),
            "no-store, no-cache, must-revalidate".to_string(),
        ),
    ];
    response_bytes(200, headers, data)
}

fn send_json<T: Serialize>(data: &T) -> Response {
    let payload = serde_json::to_string_pretty(data)
        .unwrap_or_else(|_| "null".to_string())
        .into_bytes();
    let headers = vec![
        ("Content-Type".to_string(), mime_for_extension("json").to_string()),
        ("Content-Length".to_string(), payload.len().to_string()),
        (
            "Cache-Control".to_string(),
            "no-store, no-cache, must-revalidate".to_string(),
        ),
    ];
    response_bytes(200, headers, payload)
}

fn send_error(code: u16, message: &str) -> Response {
    let explain = match code {
        400 => "Bad request syntax or unsupported method",
        401 => "Authorization required",
        404 => "Nothing matches the given URI",
        416 => "Cannot satisfy request range",
        500 => "The server encountered an internal error and was unable to complete your request.",
        501 => "Server does not support this operation",
        _ => "Unknown error",
    };
    let body = format!(
        "<!DOCTYPE HTML>\n<html lang=\"en\">\n    <head>\n        <meta charset=\"utf-8\">\n        <title>Error response</title>\n    </head>\n    <body>\n        <h1>Error response</h1>\n        <p>Error code: {}</p>\n        <p>Message: {}.</p>\n        <p>Error code explanation: {} - {}.</p>\n    </body>\n</html>\n",
        code,
        xml_escape(message),
        code,
        explain
    );
    let data = body.into_bytes();
    let headers = vec![
        (
            "Content-Type".to_string(),
            "text/html;charset=utf-8".to_string(),
        ),
        ("Content-Length".to_string(), data.len().to_string()),
        ("Connection".to_string(), "close".to_string()),
    ];
    response_bytes(code, headers, data)
}

fn send_file_response(file_path: &Path, file_type: &str, range_header: Option<&str>) -> Response {
    if !file_path.is_file() {
        return send_error(404, "Arquivo não encontrado");
    }

    let file_size = match fs::metadata(file_path) {
        Ok(meta) => meta.len() as i64,
        Err(_) => return send_error(404, "Arquivo não encontrado"),
    };
    let mime = mime_for_extension(file_type);
    let filename = file_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut start: i64 = 0;
    let mut end: i64 = file_size - 1;
    let mut status_code: u16 = 200;

    if let Some(range_header) = range_header {
        if let Some(rest) = range_header.strip_prefix("bytes=") {
            let mut parts = rest.splitn(2, '-');
            let start_part = parts.next().unwrap_or("");
            let end_part = parts.next();
            let parsed = (|| -> Result<(i64, i64), ()> {
                let mut new_start = 0i64;
                let mut new_end = file_size - 1;
                if !start_part.is_empty() {
                    new_start = start_part.trim().parse::<i64>().map_err(|_| ())?;
                }
                if let Some(end_part) = end_part {
                    if !end_part.is_empty() {
                        new_end = end_part.trim().parse::<i64>().map_err(|_| ())?;
                    }
                }
                Ok((new_start, new_end))
            })();
            match parsed {
                Ok((new_start, new_end)) => {
                    start = new_start;
                    end = new_end;
                    if start < file_size {
                        if end > file_size - 1 {
                            end = file_size - 1;
                        }
                        status_code = 206;
                    } else {
                        return send_error(416, "Faixa solicitada inválida");
                    }
                }
                Err(_) => {
                    start = 0;
                    end = file_size - 1;
                }
            }
        }
    }

    let length = end - start + 1;
    let mut headers: Vec<(String, String)> = vec![
        ("Content-Type".to_string(), mime.to_string()),
        ("Accept-Ranges".to_string(), "bytes".to_string()),
        ("Content-Length".to_string(), length.to_string()),
    ];

    if matches!(file_type, "epub" | "pdf" | "mobi" | "azw3" | "kfx" | "cbz" | "fb2") {
        let ascii_name: String = filename
            .chars()
            .map(|ch| if ch.is_ascii() { ch } else { '?' })
            .collect::<String>()
            .replace('"', "");
        let encoded_name = quote(&filename);
        headers.push((
            "Content-Disposition".to_string(),
            format!(
                "attachment; filename=\"{}\"; filename*=UTF-8''{}",
                ascii_name, encoded_name
            ),
        ));
    }

    if status_code == 206 {
        headers.push((
            "Content-Range".to_string(),
            format!("bytes {}-{}/{}", start, end, file_size),
        ));
    }

    if matches!(file_type, "css" | "js" | "jpg" | "jpeg" | "png" | "svg") {
        headers.push((
            "Cache-Control".to_string(),
            "public, max-age=86400".to_string(),
        ));
    }

    let mut file = match File::open(file_path) {
        Ok(file) => file,
        Err(exc) => return send_error(500, &format!("Erro interno: {}", exc)),
    };
    if let Err(exc) = file.seek(SeekFrom::Start(start.max(0) as u64)) {
        return send_error(500, &format!("Erro interno: {}", exc));
    }

    Response {
        status: status_code,
        headers,
        body: Body::FileRange {
            file,
            len: length.max(0) as u64,
        },
    }
}

fn serve_file(file_path: &Path, file_type: &str, req: &Request) -> Response {
    if file_path.is_file() {
        send_file_response(file_path, file_type, req.header("range"))
    } else {
        let name = file_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        send_error(404, &format!("Arquivo {} não encontrado", name))
    }
}

fn parse_qs(raw: &str) -> HashMap<String, Vec<String>> {
    let mut result: HashMap<String, Vec<String>> = HashMap::new();
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name_raw, value_raw) = match pair.split_once('=') {
            Some((name, value)) => (name, value),
            None => (pair, ""),
        };
        let name = bookmeta::percent_decode(name_raw, true);
        let value = bookmeta::percent_decode(value_raw, true);
        if value.is_empty() {
            continue;
        }
        result.entry(name).or_default().push(value);
    }
    result
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn check_auth(req: &Request, cfg: &Config) -> bool {
    if !cfg.auth_enabled {
        return true;
    }
    let Some(header) = req.header("authorization") else {
        return false;
    };
    let Some(encoded) = header.strip_prefix("Basic ") else {
        return false;
    };
    let cleaned: String = encoded
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '='))
        .collect();
    let decoded = match base64::engine::general_purpose::STANDARD.decode(cleaned.as_bytes()) {
        Ok(bytes) => bytes,
        Err(_) => return false,
    };
    let text = String::from_utf8_lossy(&decoded);
    let Some((username, password)) = text.split_once(':') else {
        return false;
    };
    constant_time_eq(username.as_bytes(), cfg.username.as_bytes())
        && constant_time_eq(password.as_bytes(), cfg.password.as_bytes())
}

fn get_base_url(req: &Request, port: u16) -> String {
    let forwarded_proto = req
        .header("x-forwarded-proto")
        .and_then(|value| value.split(',').next())
        .map(|value| value.trim().to_lowercase())
        .unwrap_or_default();
    let scheme = if forwarded_proto == "https" || forwarded_proto == "http" {
        forwarded_proto
    } else {
        "http".to_string()
    };
    match req.header("host") {
        Some(host) if !host.is_empty() => format!("{}://{}", scheme, host),
        _ => format!("{}://127.0.0.1:{}", scheme, port),
    }
}

fn handle_request(req: &Request, index: &Arc<LibraryIndex>, cfg: &Config) -> Response {
    match req.method.as_str() {
        "OPTIONS" => Response {
            status: 204,
            headers: Vec::new(),
            body: Body::Empty,
        },
        "GET" => handle_get(req, index, cfg),
        "HEAD" => handle_head(req, index, cfg),
        _ => send_error(501, "Unsupported method"),
    }
}

fn split_target(target: &str) -> (&str, &str) {
    match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target, ""),
    }
}

fn handle_get(req: &Request, index: &Arc<LibraryIndex>, cfg: &Config) -> Response {
    let base_url = get_base_url(req, cfg.port);
    let (path, raw_query) = split_target(&req.target);
    let query = parse_qs(raw_query);

    if path != "/health" && path != "/robots.txt" && !check_auth(req, cfg) {
        return Response {
            status: 401,
            headers: vec![
                (
                    "WWW-Authenticate".to_string(),
                    "Basic realm=\"Biblioteca OPDS\", charset=\"UTF-8\"".to_string(),
                ),
                ("Content-Length".to_string(), "0".to_string()),
            ],
            body: Body::Empty,
        };
    }

    // Web UI
    if path == "/" || path == "/index.html" {
        return serve_file(&cfg.web_dir.join("index.html"), "html", req);
    }
    if path == "/web/style.css" {
        return serve_file(&cfg.web_dir.join("style.css"), "css", req);
    }
    if path == "/web/app.js" {
        return serve_file(&cfg.web_dir.join("app.js"), "js", req);
    }

    // Health check
    if path == "/health" {
        #[derive(Serialize)]
        struct Health {
            status: &'static str,
            books_count: usize,
        }
        return send_json(&Health {
            status: "ok",
            books_count: index.count(),
        });
    }

    // Impede indexação por buscadores
    if path == "/robots.txt" {
        return send_bytes(
            b"User-agent: *\nDisallow: /\n".to_vec(),
            "text/plain; charset=utf-8",
            None,
        );
    }

    // JSON API usada pela interface web
    if path == "/api/books" {
        let author = query.get("author").and_then(|values| values.first()).map(|v| v.as_str());
        let tag = query.get("tag").and_then(|values| values.first()).map(|v| v.as_str());
        let q = query.get("q").and_then(|values| values.first()).map(|v| v.as_str());
        let books = index.books(author, tag, q);
        return send_json(&books);
    }
    if path == "/api/authors" {
        return send_json(&index.authors());
    }
    if path == "/api/tags" {
        return send_json(&index.tags());
    }
    if path == "/api/stats" {
        return send_json(&index.stats());
    }

    // Catálogo OPDS
    if path == "/opds" || path == "/opds/" {
        let entries = vec![
            make_navigation_entry(
                "Todos os Livros",
                "all-books",
                "Listar todos os livros da biblioteca",
                "/opds/books",
                &base_url,
            ),
            make_navigation_entry(
                "Livros Recentes",
                "recent-books",
                "Livros adicionados ou alterados recentemente",
                "/opds/recent",
                &base_url,
            ),
            make_navigation_entry(
                "Autores",
                "authors",
                "Navegar pela biblioteca por autor",
                "/opds/authors",
                &base_url,
            ),
            make_navigation_entry(
                "Tags",
                "tags",
                "Navegar pela biblioteca por tag",
                "/opds/tags",
                &base_url,
            ),
        ];
        let feed = build_xml_feed(
            "Biblioteca Local",
            "root",
            "/opds",
            Some(&entries),
            None,
            true,
            &base_url,
        );
        return send_xml(feed);
    }

    if path == "/opds/books" {
        let books = index.books(None, None, None);
        let entries: Vec<String> = books.iter().map(|book| make_book_entry(book, &base_url)).collect();
        let feed = build_xml_feed(
            "Todos os Livros",
            "all-books",
            "/opds/books",
            Some(&entries),
            Some("/opds"),
            true,
            &base_url,
        );
        return send_xml(feed);
    }

    if path == "/opds/recent" {
        let books = index.recent(30);
        let entries: Vec<String> = books.iter().map(|book| make_book_entry(book, &base_url)).collect();
        let feed = build_xml_feed(
            "Livros Recentes",
            "recent",
            "/opds/recent",
            Some(&entries),
            Some("/opds"),
            true,
            &base_url,
        );
        return send_xml(feed);
    }

    if path == "/opds/authors" {
        let entries: Vec<String> = index
            .authors()
            .iter()
            .map(|author| {
                make_navigation_entry(
                    &format!("{} ({})", author.name, author.book_count),
                    &format!("author-{}", author.id),
                    &format!("Ver livros de {}", author.name),
                    &format!("/opds/author/{}", author.id),
                    &base_url,
                )
            })
            .collect();
        let feed = build_xml_feed(
            "Autores",
            "authors",
            "/opds/authors",
            Some(&entries),
            Some("/opds"),
            true,
            &base_url,
        );
        return send_xml(feed);
    }

    if let Some(author_id) = path.strip_prefix("/opds/author/") {
        let author_id = author_id.rsplit('/').next().unwrap_or(author_id);
        let author_name = index
            .authors()
            .into_iter()
            .find(|author| author.id == author_id)
            .map(|author| author.name)
            .unwrap_or_else(|| "Autor".to_string());
        let books = index.books(Some(author_id), None, None);
        let entries: Vec<String> = books.iter().map(|book| make_book_entry(book, &base_url)).collect();
        let feed = build_xml_feed(
            &format!("Livros de {}", author_name),
            &format!("author-{}", author_id),
            path,
            Some(&entries),
            Some("/opds/authors"),
            true,
            &base_url,
        );
        return send_xml(feed);
    }

    if path == "/opds/tags" {
        let entries: Vec<String> = index
            .tags()
            .iter()
            .map(|tag| {
                make_navigation_entry(
                    &format!("{} ({})", tag.name, tag.book_count),
                    &format!("tag-{}", tag.id),
                    &format!("Ver livros com a tag {}", tag.name),
                    &format!("/opds/tag/{}", tag.id),
                    &base_url,
                )
            })
            .collect();
        let feed = build_xml_feed(
            "Tags",
            "tags",
            "/opds/tags",
            Some(&entries),
            Some("/opds"),
            true,
            &base_url,
        );
        return send_xml(feed);
    }

    if let Some(tag_id) = path.strip_prefix("/opds/tag/") {
        let tag_id = tag_id.rsplit('/').next().unwrap_or(tag_id);
        let tag_name = index
            .tags()
            .into_iter()
            .find(|tag| tag.id == tag_id)
            .map(|tag| tag.name)
            .unwrap_or_else(|| "Tag".to_string());
        let books = index.books(None, Some(tag_id), None);
        let entries: Vec<String> = books.iter().map(|book| make_book_entry(book, &base_url)).collect();
        let feed = build_xml_feed(
            &format!("Livros com a tag: {}", tag_name),
            &format!("tag-{}", tag_id),
            path,
            Some(&entries),
            Some("/opds/tags"),
            true,
            &base_url,
        );
        return send_xml(feed);
    }

    if path == "/opds/search" {
        let search_query = query
            .get("q")
            .and_then(|values| values.first())
            .cloned()
            .unwrap_or_default();
        let books = index.books(None, None, Some(&search_query));
        let entries: Vec<String> = books.iter().map(|book| make_book_entry(book, &base_url)).collect();
        let path_self = format!("{}?q={}", path, quote(&search_query));
        let feed = build_xml_feed(
            &format!("Busca: '{}'", search_query),
            "search-results",
            &path_self,
            Some(&entries),
            Some("/opds"),
            false,
            &base_url,
        );
        return send_xml(feed);
    }

    if path == "/opds/search.xml" {
        let search_xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<OpenSearchDescription xmlns=\"http://a9.com/-/spec/opensearch/1.1/\">\n  <ShortName>Biblioteca Local</ShortName>\n  <Description>Buscar livros na biblioteca</Description>\n  <InputEncoding>UTF-8</InputEncoding>\n  <OutputEncoding>UTF-8</OutputEncoding>\n  <Url type=\"{}\" template=\"{}/opds/search?q={{searchTerms}}\"/>\n</OpenSearchDescription>",
            mime_for_extension("atom"),
            xml_attr(&base_url)
        );
        let headers = vec![(
            "Content-Type".to_string(),
            "application/opensearchdescription+xml; charset=utf-8".to_string(),
        )];
        return response_bytes(200, headers, search_xml.into_bytes());
    }

    // Capas
    if let Some(book_id) = path.strip_prefix("/cover/") {
        let book_id = book_id.rsplit('/').next().unwrap_or(book_id);
        let Some(book) = index.get(book_id) else {
            return send_error(404, "Livro não encontrado");
        };
        if let Some((data, mime)) = index.get_cover(book_id) {
            return send_bytes(data, &mime, Some(3600));
        }
        let author = book.authors.join(" & ");
        let svg = get_svg_cover(&book.title, &author);
        return send_bytes(svg, "image/svg+xml", Some(3600));
    }

    // Download do arquivo
    if let Some(rest) = path.strip_prefix("/book/") {
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        if parts.len() != 3 {
            return send_error(404, "Formato de URL inválido");
        }
        let _ = rest;
        let book_id = parts[1];
        let requested_format = parts[2].to_lowercase();
        let Some(book) = index.get(book_id) else {
            return send_error(404, "Livro ou formato não encontrado");
        };
        if !book
            .formats
            .keys()
            .any(|format| format.to_lowercase() == requested_format)
        {
            return send_error(404, "Livro ou formato não encontrado");
        }
        let Some(file_path) = index.get_path(book_id) else {
            return send_error(404, "Arquivo não encontrado");
        };
        if !file_path.is_file() {
            return send_error(404, "Arquivo não encontrado");
        }
        return send_file_response(&file_path, &requested_format, req.header("range"));
    }

    send_error(404, "Página não encontrada")
}

fn handle_head(req: &Request, index: &Arc<LibraryIndex>, cfg: &Config) -> Response {
    let (path, _raw_query) = split_target(&req.target);

    if path != "/health" && path != "/robots.txt" && !check_auth(req, cfg) {
        return Response {
            status: 401,
            headers: vec![
                (
                    "WWW-Authenticate".to_string(),
                    "Basic realm=\"Biblioteca OPDS\", charset=\"UTF-8\"".to_string(),
                ),
                ("Content-Length".to_string(), "0".to_string()),
            ],
            body: Body::Empty,
        };
    }

    if path == "/health" || path == "/robots.txt" {
        let content_type = if path == "/health" {
            mime_for_extension("json")
        } else {
            "text/plain; charset=utf-8"
        };
        return send_head(200, content_type, 0);
    }

    if path == "/" || path == "/index.html" {
        return send_head(200, "text/html; charset=utf-8", 0);
    }
    if path == "/web/style.css" {
        return send_head(200, mime_for_extension("css"), 0);
    }
    if path == "/web/app.js" {
        return send_head(200, mime_for_extension("js"), 0);
    }

    if path.starts_with("/book/") {
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        if parts.len() == 3 {
            let book_id = parts[1];
            let requested_format = parts[2].to_lowercase();
            if let Some(book) = index.get(book_id) {
                if book
                    .formats
                    .keys()
                    .any(|format| format.to_lowercase() == requested_format)
                {
                    if let Some(file_path) = index.get_path(book_id) {
                        if file_path.is_file() {
                            let size = fs::metadata(&file_path).map(|m| m.len()).unwrap_or(0);
                            return send_head(
                                200,
                                mime_for_extension(&requested_format),
                                size as usize,
                            );
                        }
                    }
                }
            }
        }
        return send_error(404, "Not Found");
    }

    if let Some(book_id) = path.strip_prefix("/cover/") {
        let book_id = book_id.rsplit('/').next().unwrap_or(book_id);
        let Some(book) = index.get(book_id) else {
            return send_error(404, "Not Found");
        };
        if let Some((data, mime)) = index.get_cover(book_id) {
            return send_head(200, &mime, data.len());
        }
        let svg = get_svg_cover(&book.title, &book.authors.join(" & "));
        return send_head(200, "image/svg+xml", svg.len());
    }

    if path.starts_with("/opds") {
        return send_head(200, mime_for_extension("atom"), 0);
    }
    if path.starts_with("/api/") {
        return send_head(200, mime_for_extension("json"), 0);
    }

    send_error(404, "Not Found")
}

fn read_request(reader: &mut BufReader<TcpStream>, client_ip: String) -> io::Result<Option<Request>> {
    let mut line = Vec::new();
    let request_line;

    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(None);
        }
        let trimmed = String::from_utf8_lossy(&line).trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            continue;
        }
        request_line = trimmed;
        break;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let version = parts.next().unwrap_or("HTTP/1.0").to_string();
    if method.is_empty() || target.is_empty() {
        return Ok(Some(Request {
            method: "INVALID".to_string(),
            target: "/".to_string(),
            version,
            headers: HashMap::new(),
            client_ip,
        }));
    }

    let mut headers: HashMap<String, String> = HashMap::new();
    let mut header_count = 0usize;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        let text = String::from_utf8_lossy(&line);
        let trimmed = text.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        header_count += 1;
        if header_count > 200 {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let name = name.trim().to_lowercase();
            let value = value.trim().to_string();
            headers.entry(name).or_insert(value);
        }
    }

    Ok(Some(Request {
        method,
        target,
        version,
        headers,
        client_ip,
    }))
}

fn write_response(stream: &mut TcpStream, method: &str, resp: Response) -> io::Result<()> {
    let mut head = String::new();
    head.push_str(&format!(
        "HTTP/1.0 {} {}\r\n",
        resp.status,
        reason_phrase(resp.status)
    ));
    head.push_str("Server: OPDSLocal/2.0\r\n");
    head.push_str(&format!(
        "Date: {}\r\n",
        Utc::now().format("%a, %d %b %Y %H:%M:%S GMT")
    ));
    for (name, value) in &resp.headers {
        head.push_str(&format!("{}: {}\r\n", name, value));
    }
    if !resp
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("connection"))
    {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("X-Content-Type-Options: nosniff\r\n");
    head.push_str("Referrer-Policy: no-referrer\r\n");
    head.push_str("X-Frame-Options: DENY\r\n");
    head.push_str("X-Robots-Tag: noindex, nofollow, noarchive\r\n");
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;

    if method != "HEAD" {
        match resp.body {
            Body::Bytes(data) => {
                if !data.is_empty() {
                    stream.write_all(&data)?;
                }
            }
            Body::FileRange { mut file, len } => {
                let mut remaining = len;
                let mut buffer = vec![0u8; 64 * 1024];
                while remaining > 0 {
                    let to_read = remaining.min(buffer.len() as u64) as usize;
                    let read = file.read(&mut buffer[..to_read])?;
                    if read == 0 {
                        break;
                    }
                    stream.write_all(&buffer[..read])?;
                    remaining -= read as u64;
                }
            }
            Body::Empty => {}
        }
    }
    stream.flush()
}

fn handle_connection(mut stream: TcpStream, index: Arc<LibraryIndex>, cfg: Arc<Config>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let client_ip = stream
        .peer_addr()
        .map(|addr| addr.ip().to_string())
        .unwrap_or_else(|_| "-".to_string());

    let reader_stream = match stream.try_clone() {
        Ok(clone) => clone,
        Err(_) => return,
    };
    let mut reader = BufReader::new(reader_stream);

    let request = match read_request(&mut reader, client_ip.clone()) {
        Ok(Some(request)) => request,
        Ok(None) => return,
        Err(_) => return,
    };

    let response = if request.method == "INVALID" {
        send_error(400, "Bad request")
    } else {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handle_request(&request, &index, &cfg)
        }))
        .unwrap_or_else(|_| send_error(500, "Erro interno"))
    };
    let status = response.status;
    let log_line = format!(
        "{} - - [{}] \"{} {} {}\" {} -",
        request.client_ip,
        Local::now().format("%d/%b/%Y %H:%M:%S"),
        request.method,
        request.target,
        request.version,
        status
    );
    let write_result = write_response(&mut stream, &request.method, response);
    if write_result.is_err() {
        // Cliente desconectou (BrokenPipe/ConnectionReset): ignora como no Python.
    }
    eprintln!("{}", log_line);
}

fn find_web_dir() -> PathBuf {
    if let Ok(value) = env::var("WEB_DIR") {
        if !value.is_empty() {
            return PathBuf::from(value);
        }
    }
    if let Ok(current) = env::current_dir() {
        let candidate = current.join("web");
        if candidate.join("index.html").is_file() {
            return candidate;
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(parent) = exe.parent() {
            let candidate = parent.join("web");
            if candidate.join("index.html").is_file() {
                return candidate;
            }
        }
    }
    env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join("web")
}

fn run_server() {
    let library_path_env = env::var("LIBRARY_PATH").unwrap_or_else(|_| "/home/luiz/Books".to_string());
    let library_path = if Path::new(&library_path_env).is_absolute() {
        PathBuf::from(&library_path_env)
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(&library_path_env)
    };
    let scan_interval = env::var("SCAN_INTERVAL_SECONDS")
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .unwrap_or(5.0);
    let port = env::var("PORT")
        .ok()
        .and_then(|value| value.trim().parse::<u16>().ok())
        .unwrap_or(8081);
    let cover_cache_bytes = env::var("COVER_CACHE_BYTES")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(32 * 1024 * 1024);
    let _feed_page_size = env::var("FEED_PAGE_SIZE")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(100);
    let username = env::var("OPDS_USERNAME").unwrap_or_default();
    let password = env::var("OPDS_PASSWORD").unwrap_or_default();
    let auth_enabled = !username.is_empty() && !password.is_empty();

    if !library_path.is_dir() {
        eprintln!(
            "ERRO: a pasta da biblioteca não existe: {}",
            library_path.display()
        );
        std::process::exit(1);
    }

    println!("{}", "=".repeat(64));
    println!(" Servidor OPDS Local");
    println!(" Biblioteca: {}", library_path.display());
    println!(" Varredura automática a cada {:.0}s", scan_interval);
    println!("{}", "=".repeat(64));

    let index = Arc::new(LibraryIndex::new(
        library_path.clone(),
        scan_interval,
        cover_cache_bytes,
    ));
    index.start();

    let listener = match TcpListener::bind(("0.0.0.0", port)) {
        Ok(listener) => listener,
        Err(exc) => {
            eprintln!("ERRO: não foi possível abrir a porta {}: {}", port, exc);
            std::process::exit(1);
        }
    };

    let cfg = Arc::new(Config {
        port,
        web_dir: find_web_dir(),
        username,
        password,
        auth_enabled,
    });

    println!(" Interface web: http://localhost:{}", port);
    println!(" Catálogo OPDS: http://localhost:{}/opds", port);
    println!(" Livros indexados: {}", index.count());
    println!(" Pressione Ctrl+C para encerrar.");
    println!("{}", "=".repeat(64));

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let index = Arc::clone(&index);
                let cfg = Arc::clone(&cfg);
                thread::spawn(move || handle_connection(stream, index, cfg));
            }
            Err(exc) => {
                eprintln!("[http] erro ao aceitar conexão: {}", exc);
            }
        }
    }
}

fn run_healthcheck() -> i32 {
    use std::net::ToSocketAddrs;
    let port = env::var("PORT")
        .ok()
        .and_then(|value| value.trim().parse::<u16>().ok())
        .unwrap_or(8081);
    let addr = match format!("127.0.0.1:{}", port).to_socket_addrs().ok().and_then(|mut it| it.next()) {
        Some(addr) => addr,
        None => return 1,
    };
    let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_secs(3)) {
        Ok(stream) => stream,
        Err(_) => return 1,
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    if write!(stream, "GET /health HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").is_err() {
        return 1;
    }
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    let status_ok = response
        .lines()
        .next()
        .map(|line| {
            let mut parts = line.split_whitespace();
            parts.next().map(|v| v.starts_with("HTTP/")).unwrap_or(false)
                && parts.next() == Some("200")
        })
        .unwrap_or(false);
    if status_ok {
        0
    } else {
        1
    }
}

fn main() {
    if env::args().any(|arg| arg == "--healthcheck") {
        std::process::exit(run_healthcheck());
    }
    run_server();
}
