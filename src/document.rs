//! File decoding, newline preservation, and bounded read-only access to large files.
//!
//! Editable files are limited to 8 MiB. Large-file offsets refer to bytes in the
//! original file (including any BOM); pages contain at most 64 KiB of source data.
//! Only UTF-8 and BOM-marked UTF-16 are supported. Search is case-sensitive.
use std::{
    fs::{self, File},
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const PAGE_BYTES: u64 = 256 * 1024;
pub const LARGE_FILE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Plain,
    Markdown,
    Json,
    Jsonc,
    Xml,
    Html,
    Css,
    JavaScript,
    TypeScript,
    Rust,
    Python,
    Toml,
    Yaml,
    Shell,
    Sql,
}
impl Language {
    pub fn detect(path: &Path) -> Self {
        match path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "md" | "markdown" => Self::Markdown,
            "json" => Self::Json,
            "jsonc" => Self::Jsonc,
            "xml" | "svg" => Self::Xml,
            "html" | "htm" => Self::Html,
            "css" => Self::Css,
            "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
            "ts" | "tsx" | "mts" | "cts" => Self::TypeScript,
            "rs" => Self::Rust,
            "py" => Self::Python,
            "toml" => Self::Toml,
            "yaml" | "yml" => Self::Yaml,
            "sh" | "bash" | "zsh" => Self::Shell,
            "sql" => Self::Sql,
            _ => Self::Plain,
        }
    }
    pub fn can_format(self) -> bool {
        matches!(
            self,
            Self::Markdown
                | Self::Json
                | Self::Xml
                | Self::Html
                | Self::Css
                | Self::JavaScript
                | Self::TypeScript
        )
    }
    pub fn can_validate(self) -> bool {
        matches!(
            self,
            Self::Json | Self::Xml | Self::Html | Self::Css | Self::JavaScript | Self::TypeScript
        )
    }
    /// Infers a likely language from buffer contents for untitled/plain documents.
    pub fn detect_content(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        // Shebang
        if let Some(first_line) = trimmed.lines().next() {
            if first_line.starts_with("#!") {
                let lower = first_line.to_ascii_lowercase();
                if lower.contains("python") {
                    return Some(Self::Python);
                }
                if lower.contains("node") || lower.contains("deno") || lower.contains("bun") {
                    return Some(Self::JavaScript);
                }
                if lower.contains("sh") || lower.contains("bash") || lower.contains("zsh") {
                    return Some(Self::Shell);
                }
            }
        }
        // JSON / JSONC (check before CSS/JS because objects start with `{`)
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            if serde_json::from_str::<serde::de::IgnoredAny>(trimmed).is_ok() {
                return Some(Self::Json);
            }
            // Likely JSON being edited (e.g. `{"key":` or `[\n  {` or invalid JSON draft)
            let after = trimmed[1..].trim_start();
            if trimmed.starts_with('{') && (after.starts_with('"') || after.starts_with('}')) {
                if trimmed.contains("//") || trimmed.contains("/*") {
                    return Some(Self::Jsonc);
                }
                return Some(Self::Json);
            }
            if trimmed.starts_with('[')
                && (after.starts_with('{') || after.starts_with('"') || after.starts_with('['))
            {
                if trimmed.contains("//") || trimmed.contains("/*") {
                    return Some(Self::Jsonc);
                }
                return Some(Self::Json);
            }
        }
        // HTML / XML
        if trimmed.starts_with('<') {
            let head: String = trimmed.chars().take(128).collect();
            let lower = head.to_ascii_lowercase();
            if lower.starts_with("<!doctype html")
                || lower.starts_with("<html")
                || lower.starts_with("<head")
                || lower.starts_with("<body")
                || lower.starts_with("<div")
                || lower.starts_with("<section")
                || lower.starts_with("<main")
                || lower.starts_with("<article")
                || lower.starts_with("<span")
                || lower.starts_with("<p>")
                || lower.starts_with("<p ")
                || lower.starts_with("<h1")
                || lower.starts_with("<script")
                || lower.starts_with("<style")
            {
                return Some(Self::Html);
            }
            if lower.starts_with("<?xml")
                || lower.starts_with("<svg")
                || (trimmed.contains("</") || trimmed.contains("/>"))
            {
                return Some(Self::Xml);
            }
        }
        // SQL
        let upper_start: String = trimmed
            .chars()
            .take(40)
            .collect::<String>()
            .to_ascii_uppercase();
        if (upper_start.starts_with("SELECT ") && trimmed.to_ascii_uppercase().contains(" FROM "))
            || upper_start.starts_with("CREATE TABLE")
            || upper_start.starts_with("INSERT INTO")
            || upper_start.starts_with("UPDATE ")
            || upper_start.starts_with("DELETE FROM")
            || upper_start.starts_with("ALTER TABLE")
        {
            return Some(Self::Sql);
        }
        // Rust
        if trimmed.contains("fn main(")
            || trimmed.contains("use std::")
            || trimmed.starts_with("pub fn ")
            || trimmed.starts_with("pub struct ")
            || trimmed.starts_with("impl ")
        {
            return Some(Self::Rust);
        }
        // TypeScript / JavaScript
        let has_js_kw = trimmed.starts_with("import ")
            || trimmed.starts_with("export ")
            || trimmed.starts_with("const ")
            || trimmed.starts_with("let ")
            || trimmed.starts_with("function ")
            || trimmed.starts_with("async function ")
            || trimmed.starts_with("interface ")
            || trimmed.starts_with("type ")
            || trimmed.contains("console.log(")
            || trimmed.contains(" => ");
        if has_js_kw {
            let has_ts = trimmed.starts_with("interface ")
                || trimmed.contains("\ninterface ")
                || trimmed.starts_with("type ")
                || trimmed.contains(": string")
                || trimmed.contains(": number")
                || trimmed.contains(": boolean")
                || trimmed.contains(": void");
            return Some(if has_ts {
                Self::TypeScript
            } else {
                Self::JavaScript
            });
        }
        // CSS
        if (trimmed.contains('{') && trimmed.contains('}') && trimmed.contains(':'))
            && (trimmed.starts_with('.')
                || trimmed.starts_with('#')
                || trimmed.starts_with('@')
                || trimmed.starts_with(":root")
                || trimmed.starts_with("body")
                || trimmed.starts_with("html")
                || trimmed.contains("color:")
                || trimmed.contains("display:")
                || trimmed.contains("background"))
        {
            return Some(Self::Css);
        }
        // Python
        if trimmed.starts_with("def ")
            || trimmed.starts_with("from ") && trimmed.contains(" import ")
            || (trimmed.starts_with("class ") && trimmed.contains("):"))
        {
            return Some(Self::Python);
        }
        // TOML
        if let Some(first_line) = trimmed.lines().next() {
            if first_line.starts_with('[')
                && first_line.ends_with(']')
                && trimmed.lines().skip(1).any(|l| l.contains(" = "))
            {
                return Some(Self::Toml);
            }
        }
        // Markdown
        if trimmed.starts_with("# ")
            || trimmed.starts_with("## ")
            || trimmed.starts_with("### ")
            || trimmed.contains("\n```")
            || trimmed.starts_with("```")
        {
            return Some(Self::Markdown);
        }
        // YAML
        if trimmed.starts_with("---\n") || trimmed.starts_with("---\r\n") {
            return Some(Self::Yaml);
        }
        None
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Plain => "Plain Text",
            Self::Markdown => "Markdown",
            Self::Json => "JSON",
            Self::Jsonc => "JSONC",
            Self::Xml => "XML",
            Self::Html => "HTML",
            Self::Css => "CSS",
            Self::JavaScript => "JavaScript",
            Self::TypeScript => "TypeScript",
            Self::Rust => "Rust",
            Self::Python => "Python",
            Self::Toml => "TOML",
            Self::Yaml => "YAML",
            Self::Shell => "Shell",
            Self::Sql => "SQL",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum Encoding {
    #[default]
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    Latin1,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum Eol {
    #[default]
    Lf,
    CrLf,
    Cr,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct FileFormat {
    encoding: Encoding,
    eol: Eol,
}
impl FileFormat {
    pub fn label(self) -> &'static str {
        match self.encoding {
            Encoding::Utf8 => "UTF-8",
            Encoding::Utf8Bom => "UTF-8 BOM",
            Encoding::Utf16Le => "UTF-16 LE",
            Encoding::Utf16Be => "UTF-16 BE",
            Encoding::Latin1 => "ISO-8859-1",
        }
    }
    pub fn eol_label(self) -> &'static str {
        match self.eol {
            Eol::Lf => "LF",
            Eol::CrLf => "CRLF",
            Eol::Cr => "CR",
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
}
impl Stamp {
    fn read(path: &Path) -> io::Result<Self> {
        Ok(Self::from_metadata(&fs::metadata(path)?))
    }

    pub fn read_path(path: &Path) -> io::Result<Self> {
        Self::read(path)
    }

    pub fn to_parts(&self) -> (u64, Option<u64>, Option<u32>) {
        match self
            .modified
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        {
            Some(dur) => (self.len, Some(dur.as_secs()), Some(dur.subsec_nanos())),
            None => (self.len, None, None),
        }
    }

    pub fn from_parts(len: u64, secs: Option<u64>, nanos: Option<u32>) -> Self {
        let modified = secs.map(|s| UNIX_EPOCH + Duration::new(s, nanos.unwrap_or(0)));
        Self { len, modified }
    }

    fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
        }
    }
}
pub enum Opened {
    Text {
        text: String,
        format: FileFormat,
        stamp: Stamp,
    },
    Large(LargeFile),
}
pub struct LargeFile {
    file: File,
    len: u64,
    encoding: Encoding,
    bom: u64,
    format: FileFormat,
}
pub struct Page {
    pub start: u64,
    pub end: u64,
    pub text: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LargeMatch {
    pub offset: u64,
    pub snippet: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LargeSearchAll {
    pub matches: Vec<LargeMatch>,
    pub total: usize,
    pub truncated: bool,
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn encoding(bytes: &[u8]) -> (Encoding, usize) {
    if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
        (Encoding::Utf8Bom, 3)
    } else if bytes.starts_with(&[0xff, 0xfe]) {
        (Encoding::Utf16Le, 2)
    } else if bytes.starts_with(&[0xfe, 0xff]) {
        (Encoding::Utf16Be, 2)
    } else {
        (Encoding::Utf8, 0)
    }
}
fn decode(bytes: &[u8], enc: Encoding) -> io::Result<String> {
    let text = match enc {
        Encoding::Utf8 | Encoding::Utf8Bom => std::str::from_utf8(bytes)
            .map_err(|_| invalid("File is not valid UTF-8"))?
            .to_owned(),
        Encoding::Latin1 => {
            if bytes.contains(&0) {
                return Err(invalid("Binary files are not supported"));
            }
            bytes.iter().map(|&b| b as char).collect()
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            if bytes.len() % 2 != 0 {
                return Err(invalid("File has incomplete UTF-16 data"));
            }
            let words = bytes.chunks_exact(2).map(|b| {
                if enc == Encoding::Utf16Le {
                    u16::from_le_bytes([b[0], b[1]])
                } else {
                    u16::from_be_bytes([b[0], b[1]])
                }
            });
            String::from_utf16(&words.collect::<Vec<_>>())
                .map_err(|_| invalid("File is not valid UTF-16"))?
        }
    };
    if text.contains('\0') {
        return Err(invalid("Binary files are not supported"));
    }
    Ok(text)
}

fn decode_large_slice(bytes: &[u8], enc: Encoding) -> io::Result<String> {
    match decode(bytes, enc) {
        Ok(text) => Ok(text),
        Err(_) if matches!(enc, Encoding::Utf8 | Encoding::Utf8Bom) && !bytes.contains(&0) => {
            // Large files declared as UTF-8 or ISO-8859-1 may contain single-byte Latin-1
            // characters deeper in the file; decode valid UTF-8 runs and map stray bytes as Latin-1.
            let mut out = String::with_capacity(bytes.len());
            let mut i = 0;
            while i < bytes.len() {
                match std::str::from_utf8(&bytes[i..]) {
                    Ok(valid) => {
                        out.push_str(valid);
                        break;
                    }
                    Err(err) => {
                        let valid_len = err.valid_up_to();
                        if valid_len > 0 {
                            out.push_str(&String::from_utf8_lossy(&bytes[i..i + valid_len]));
                            i += valid_len;
                        }
                        if i < bytes.len() {
                            out.push(bytes[i] as char);
                            i += 1;
                        }
                    }
                }
            }
            Ok(out)
        }
        Err(err) => Err(err),
    }
}

fn declares_latin1(sample: &[u8]) -> bool {
    let head = &sample[..sample.len().min(256)];
    let lower: String = head
        .iter()
        .map(|&b| (b as char).to_ascii_lowercase())
        .collect();
    lower.contains("encoding=\"iso-8859-1\"")
        || lower.contains("encoding='iso-8859-1'")
        || lower.contains("encoding=\"windows-1252\"")
        || lower.contains("encoding='windows-1252'")
        || lower.contains("charset=iso-8859-1")
        || lower.contains("charset=windows-1252")
}
fn normalize(text: String) -> String {
    let mut breaks = memchr::memchr_iter(b'\r', text.as_bytes()).peekable();
    if breaks.peek().is_none() {
        return text;
    }
    let mut output = String::with_capacity(text.len());
    let mut start = 0;
    for end in breaks {
        output.push_str(&text[start..end]);
        output.push('\n');
        start = end + 1 + usize::from(text.as_bytes().get(end + 1) == Some(&b'\n'));
    }
    output.push_str(&text[start..]);
    output
}
fn detect_eol(text: &str) -> Eol {
    for (i, b) in text.bytes().enumerate() {
        if b == b'\r' {
            return if text.as_bytes().get(i + 1) == Some(&b'\n') {
                Eol::CrLf
            } else {
                Eol::Cr
            };
        } else if b == b'\n' {
            return Eol::Lf;
        }
    }
    Eol::Lf
}
#[cfg(test)]
pub fn open(path: &Path) -> io::Result<Opened> {
    open_with_progress(path, || false, |_, _| {})
}

pub fn open_with_progress(
    path: &Path,
    cancelled: impl Fn() -> bool,
    mut on_progress: impl FnMut(u64, u64),
) -> io::Result<Opened> {
    if cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Open cancelled"));
    }
    let meta = fs::metadata(path)?;
    if meta.is_dir() {
        return Err(io::Error::other(
            "Directories cannot be opened as text files",
        ));
    }
    let mut file = File::open(path)?;
    let stamp = Stamp::from_metadata(&file.metadata()?);
    on_progress(0, stamp.len);
    let mut prefix = [0u8; 3];
    let mut n = 0;
    while n < prefix.len() {
        if cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Open cancelled"));
        }
        let read = file.read(&mut prefix[n..])?;
        if read == 0 {
            break;
        }
        n += read;
    }
    let (enc, bom) = encoding(&prefix[..n]);
    if stamp.len > LARGE_FILE_BYTES {
        if matches!(enc, Encoding::Utf16Le | Encoding::Utf16Be) && (stamp.len - bom as u64) % 2 != 0
        {
            return Err(invalid("File has incomplete UTF-16 data"));
        }
        file.seek(SeekFrom::Start(bom as u64))?;
        let mut sample = vec![0; (64 * 1024).min(PAGE_BYTES as usize)];
        let n = file.read(&mut sample)?;
        if cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Open cancelled"));
        }
        sample.truncate(n);
        let mut enc = enc;
        if enc == Encoding::Utf8 && declares_latin1(&sample) {
            enc = Encoding::Latin1;
        }
        // A bounded sample can end inside a multi-byte character.
        let mut decoded = None;
        for trim in 0..=4.min(sample.len()) {
            if let Ok(text) = decode(&sample[..sample.len() - trim], enc) {
                decoded = Some(text);
                break;
            }
        }
        if decoded.is_none() && enc == Encoding::Utf8 && !sample.contains(&0) {
            enc = Encoding::Latin1;
            decoded = decode(&sample, enc).ok();
        }
        let eol = detect_eol(&decoded.ok_or_else(|| invalid("File is not supported text"))?);
        on_progress(stamp.len, stamp.len);
        return Ok(Opened::Large(LargeFile {
            file,
            len: stamp.len,
            encoding: enc,
            bom: bom as u64,
            format: FileFormat { encoding: enc, eol },
        }));
    }
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::with_capacity(stamp.len as usize + 1);
    let mut chunk = [0u8; 64 * 1024];
    let limit = stamp.len + 1;
    while (bytes.len() as u64) < limit {
        if cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Open cancelled"));
        }
        let remain = (limit - bytes.len() as u64).min(chunk.len() as u64) as usize;
        let read = file.read(&mut chunk[..remain])?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
        on_progress((bytes.len() as u64).min(stamp.len), stamp.len);
    }
    if bytes.len() as u64 != stamp.len || Stamp::read(path)? != stamp {
        return Err(io::Error::other("File changed while opening it"));
    }
    let text = decode(
        bytes
            .get(bom..)
            .ok_or_else(|| invalid("Missing text after BOM"))?,
        enc,
    )?;
    let format = FileFormat {
        encoding: enc,
        eol: detect_eol(&text),
    };
    Ok(Opened::Text {
        text: normalize(text),
        format,
        stamp,
    })
}
pub fn save(
    path: &Path,
    text: &str,
    format: FileFormat,
    expected: Option<&Stamp>,
) -> io::Result<Stamp> {
    let resolved;
    let path = if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_symlink()) {
        resolved = fs::canonicalize(path)?;
        resolved.as_path()
    } else {
        path
    };
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    let normalized = if text.contains('\r') {
        std::borrow::Cow::Owned(normalize(text.to_owned()))
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    let contents = match format.eol {
        Eol::Lf => normalized,
        Eol::CrLf => std::borrow::Cow::Owned(normalized.replace('\n', "\r\n")),
        Eol::Cr => std::borrow::Cow::Owned(normalized.replace('\n', "\r")),
    };
    match format.encoding {
        Encoding::Utf8 => tmp.write_all(contents.as_bytes())?,
        Encoding::Latin1 => {
            let bytes: Vec<u8> = contents
                .chars()
                .map(|c| u8::try_from(c as u32).unwrap_or(b'?'))
                .collect();
            tmp.write_all(&bytes)?;
        }
        Encoding::Utf8Bom => {
            tmp.write_all(&[0xef, 0xbb, 0xbf])?;
            tmp.write_all(contents.as_bytes())?;
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            tmp.write_all(if format.encoding == Encoding::Utf16Le {
                &[0xff, 0xfe]
            } else {
                &[0xfe, 0xff]
            })?;
            let mut writer = BufWriter::new(&mut tmp);
            for word in contents.encode_utf16() {
                writer.write_all(&if format.encoding == Encoding::Utf16Le {
                    word.to_le_bytes()
                } else {
                    word.to_be_bytes()
                })?;
            }
            writer.flush()?;
        }
    }
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    if let Some(expected) = expected {
        if Stamp::read(path).ok().as_ref() != Some(expected) {
            return Err(io::Error::other("File has changed on disk"));
        }
    }
    let saved = tmp.persist(path).map_err(|e| e.error)?;
    Ok(Stamp::from_metadata(&saved.metadata()?))
}
impl LargeFile {
    pub fn len(&self) -> u64 {
        self.len
    }
    pub fn bom(&self) -> u64 {
        self.bom
    }
    pub fn format(&self) -> FileFormat {
        self.format
    }
    fn read_at(&mut self, start: u64, count: usize) -> io::Result<Vec<u8>> {
        self.file.seek(SeekFrom::Start(start))?;
        let mut bytes = vec![0; count];
        let mut used = 0;
        while used < count {
            let n = self.file.read(&mut bytes[used..])?;
            if n == 0 {
                break;
            }
            used += n;
        }
        bytes.truncate(used);
        Ok(bytes)
    }
    pub fn page(&mut self, requested: u64) -> io::Result<Page> {
        let mut start = requested.max(self.bom).min(self.len);
        let utf16 = matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be);
        if utf16 {
            start -= (start - self.bom) % 2;
        }
        // Include a few surrounding bytes to align both ends with character and CRLF boundaries.
        let before = start.saturating_sub(4).max(self.bom);
        let data = self.read_at(before, ((self.len - before).min(PAGE_BYTES + 8)) as usize)?;
        let mut offset = (start - before) as usize;
        if offset > data.len() {
            return Err(io::Error::other("File was truncated. Reload it from disk."));
        }
        if utf16 {
            let word = |b: &[u8]| {
                if self.encoding == Encoding::Utf16Le {
                    u16::from_le_bytes([b[0], b[1]])
                } else {
                    u16::from_be_bytes([b[0], b[1]])
                }
            };
            if offset >= 2
                && offset + 1 < data.len()
                && (0xdc00..=0xdfff).contains(&word(&data[offset..offset + 2]))
            {
                offset -= 2;
            }
            if offset >= 2
                && offset + 1 < data.len()
                && word(&data[offset..offset + 2]) == 10
                && word(&data[offset - 2..offset]) == 13
            {
                offset -= 2;
            }
        } else {
            while offset > 0 && offset < data.len() && data[offset] & 0xc0 == 0x80 {
                offset -= 1;
            }
            if offset > 0
                && offset < data.len()
                && data[offset] == b'\n'
                && data[offset - 1] == b'\r'
            {
                offset -= 1;
            }
        }
        start = before + offset as u64;
        let mut end = (offset + PAGE_BYTES as usize).min(data.len());
        if utf16 {
            end -= (end - offset) % 2;
            let word = |b: &[u8]| {
                if self.encoding == Encoding::Utf16Le {
                    u16::from_le_bytes([b[0], b[1]])
                } else {
                    u16::from_be_bytes([b[0], b[1]])
                }
            };
            if end < data.len()
                && end >= offset + 2
                && (0xd800..=0xdbff).contains(&word(&data[end - 2..end]))
            {
                end -= 2;
            }
            if end + 1 < data.len()
                && end >= offset + 2
                && word(&data[end - 2..end]) == 13
                && word(&data[end..end + 2]) == 10
            {
                end -= 2;
            }
        } else {
            while end < data.len() && end > offset && data[end] & 0xc0 == 0x80 {
                end -= 1;
            }
            if end < data.len() && end > offset && data[end - 1] == b'\r' && data[end] == b'\n' {
                end -= 1;
            }
        }
        let text = normalize(decode_large_slice(&data[offset..end], self.encoding)?);
        Ok(Page {
            start,
            end: before + end as u64,
            text,
        })
    }
    fn encode_single_pattern(&self, text: &str, match_case: bool) -> Vec<u8> {
        let needle_cow: std::borrow::Cow<'_, str> = if match_case {
            std::borrow::Cow::Borrowed(text)
        } else {
            std::borrow::Cow::Owned(text.to_ascii_lowercase())
        };
        match self.encoding {
            Encoding::Utf8 | Encoding::Utf8Bom => needle_cow.as_bytes().to_vec(),
            Encoding::Latin1 => needle_cow
                .chars()
                .map(|c| u8::try_from(c as u32).unwrap_or(b'?'))
                .collect(),
            Encoding::Utf16Le => needle_cow
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect(),
            Encoding::Utf16Be => needle_cow
                .encode_utf16()
                .flat_map(u16::to_be_bytes)
                .collect(),
        }
    }

    fn encode_patterns(&self, needle: &str, match_case: bool) -> Vec<Vec<u8>> {
        let normalized = crate::search::normalize_newlines(needle);
        if !normalized.contains('\n') {
            let p = self.encode_single_pattern(&normalized, match_case);
            return if p.is_empty() { Vec::new() } else { vec![p] };
        }
        let mut variants = Vec::with_capacity(3);
        let lf = self.encode_single_pattern(&normalized, match_case);
        let crlf = self.encode_single_pattern(&normalized.replace('\n', "\r\n"), match_case);
        if !crlf.is_empty() {
            variants.push(crlf);
        }
        if !lf.is_empty() {
            variants.push(lf);
        }
        if self.format.eol == Eol::Cr {
            let cr = self.encode_single_pattern(&normalized.replace('\n', "\r"), match_case);
            if !cr.is_empty() {
                variants.push(cr);
            }
        }
        variants
    }

    fn lower_search_buf(&self, src: &[u8], dst: &mut Vec<u8>) {
        dst.clear();
        dst.extend_from_slice(src);
        match self.encoding {
            Encoding::Utf8 | Encoding::Utf8Bom | Encoding::Latin1 => {
                dst.make_ascii_lowercase();
            }
            Encoding::Utf16Le => {
                for pair in dst.chunks_exact_mut(2) {
                    if pair[1] == 0 && pair[0].is_ascii_uppercase() {
                        pair[0] = pair[0].to_ascii_lowercase();
                    }
                }
            }
            Encoding::Utf16Be => {
                for pair in dst.chunks_exact_mut(2) {
                    if pair[0] == 0 && pair[1].is_ascii_uppercase() {
                        pair[1] = pair[1].to_ascii_lowercase();
                    }
                }
            }
        }
    }

    fn snippet_from_buffer(&self, buffer: &[u8], at: usize, pat_len: usize) -> String {
        let utf16 = matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be);
        let pad = if utf16 { 96 } else { 48 };
        let mut s = at.saturating_sub(pad);
        let mut e = (at + pat_len + pad).min(buffer.len());
        if utf16 {
            s -= s % 2;
            e -= (e - s) % 2;
        } else {
            while s < at && (buffer[s] & 0xc0) == 0x80 {
                s += 1;
            }
            while e > at + pat_len && e < buffer.len() && (buffer[e] & 0xc0) == 0x80 {
                e -= 1;
            }
        }
        let raw = decode_large_slice(&buffer[s..e], self.encoding).unwrap_or_default();
        raw.chars()
            .map(|c| match c {
                '\r' | '\n' | '\t' => ' ',
                _ => c,
            })
            .collect::<String>()
            .trim()
            .to_owned()
    }

    #[cfg(test)]
    pub fn find(
        &mut self,
        needle: &str,
        start: u64,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<Option<u64>> {
        self.find_with_progress(
            needle,
            start,
            crate::search::SearchOptions {
                match_case: true,
                regex: false,
            },
            cancelled,
            |_, _| {},
        )
        .map(|hit| hit.map(|(offset, _)| offset))
    }

    pub fn find_with_progress(
        &mut self,
        needle: &str,
        start: u64,
        options: crate::search::SearchOptions,
        cancelled: impl Fn() -> bool,
        mut on_progress: impl FnMut(u64, u64),
    ) -> io::Result<Option<(u64, usize)>> {
        if needle.is_empty() {
            return Ok(Some((start.max(self.bom).min(self.len), 0)));
        }
        if options.regex {
            return self.find_regex_with_progress(needle, start, options, cancelled, on_progress);
        }
        let patterns = self.encode_patterns(needle, options.match_case);
        if patterns.is_empty() {
            return Ok(None);
        }
        let max_pat_len = patterns.iter().map(Vec::len).max().unwrap_or(1);
        let finders: Vec<_> = patterns
            .iter()
            .map(|p| (memchr::memmem::Finder::new(p), p.len()))
            .collect();
        let utf16 = matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be);
        let mut pos = start.max(self.bom).min(self.len);
        if utf16 && (pos - self.bom) % 2 != 0 {
            pos += 1;
        }
        let chunk_bytes: u64 = 1024 * 1024;
        let carry_len = max_pat_len.saturating_sub(1);
        let mut buffer = Vec::with_capacity(chunk_bytes as usize + carry_len);
        let mut scratch = Vec::new();
        self.file.seek(SeekFrom::Start(pos))?;
        while pos < self.len {
            if cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Search cancelled",
                ));
            }
            let carried = buffer.len();
            let read = (&mut self.file)
                .take((self.len - pos).min(chunk_bytes))
                .read_to_end(&mut buffer)?;
            if read == 0 {
                break;
            }
            let haystack: &[u8] = if options.match_case {
                &buffer
            } else {
                self.lower_search_buf(&buffer, &mut scratch);
                &scratch
            };
            let base = pos - carried as u64;
            let mut cursor = 0;
            while let Some((found, pat_len)) = find_earliest(&finders, &haystack[cursor..]) {
                let candidate = base + (cursor + found) as u64;
                if !utf16 || (candidate - self.bom) % 2 == 0 {
                    return Ok(Some((candidate, pat_len)));
                }
                cursor += found + 1;
            }
            pos += read as u64;
            on_progress(pos, self.len);
            let first = buffer.len().saturating_sub(carry_len);
            buffer.copy_within(first.., 0);
            buffer.truncate(buffer.len() - first);
        }
        Ok(None)
    }

    pub fn find_all_with_progress(
        &mut self,
        needle: &str,
        options: crate::search::SearchOptions,
        max_results: usize,
        cancelled: impl Fn() -> bool,
        mut on_progress: impl FnMut(u64, usize),
    ) -> io::Result<LargeSearchAll> {
        if needle.is_empty() {
            return Ok(LargeSearchAll {
                matches: Vec::new(),
                total: 0,
                truncated: false,
            });
        }
        if options.regex {
            return self.find_all_regex_with_progress(
                needle,
                options,
                max_results,
                cancelled,
                on_progress,
            );
        }
        let patterns = self.encode_patterns(needle, options.match_case);
        if patterns.is_empty() {
            return Ok(LargeSearchAll {
                matches: Vec::new(),
                total: 0,
                truncated: false,
            });
        }
        let max_pat_len = patterns.iter().map(Vec::len).max().unwrap_or(1);
        let finders: Vec<_> = patterns
            .iter()
            .map(|p| (memchr::memmem::Finder::new(p), p.len()))
            .collect();
        let utf16 = matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be);
        let mut pos = self.bom.min(self.len);
        let chunk_bytes: u64 = 1024 * 1024;
        let carry_len = max_pat_len.saturating_sub(1);
        let mut buffer = Vec::with_capacity(chunk_bytes as usize + carry_len);
        let mut scratch = Vec::new();
        let mut matches = Vec::new();
        let mut total = 0usize;
        let mut last_match_end: u64 = 0;
        self.file.seek(SeekFrom::Start(pos))?;

        while pos < self.len {
            if cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Search cancelled",
                ));
            }
            let carried = buffer.len();
            let read = (&mut self.file)
                .take((self.len - pos).min(chunk_bytes))
                .read_to_end(&mut buffer)?;
            if read == 0 {
                break;
            }
            let haystack: &[u8] = if options.match_case {
                &buffer
            } else {
                self.lower_search_buf(&buffer, &mut scratch);
                &scratch
            };
            let base = pos - carried as u64;
            let mut cursor = 0;
            while let Some((found, pat_len)) = find_earliest(&finders, &haystack[cursor..]) {
                let rel = cursor + found;
                let candidate = base + rel as u64;
                if (!utf16 || (candidate - self.bom) % 2 == 0) && candidate >= last_match_end {
                    total += 1;
                    last_match_end = candidate + pat_len as u64;
                    if matches.len() < max_results {
                        let snippet = self.snippet_from_buffer(&buffer, rel, pat_len);
                        matches.push(LargeMatch {
                            offset: candidate,
                            snippet,
                        });
                    }
                    cursor = rel + pat_len;
                } else {
                    cursor = rel + 1;
                }
            }
            pos += read as u64;
            on_progress(pos, total);
            let first = buffer.len().saturating_sub(carry_len);
            buffer.copy_within(first.., 0);
            buffer.truncate(buffer.len() - first);
        }

        Ok(LargeSearchAll {
            truncated: total > matches.len(),
            matches,
            total,
        })
    }

    fn trim_chunk_end(&self, data: &[u8], at_eof: bool) -> usize {
        if at_eof || data.is_empty() {
            return data.len();
        }
        let mut end = data.len();
        match self.encoding {
            Encoding::Utf16Le | Encoding::Utf16Be => {
                end -= end % 2;
                if end >= 2 {
                    let word = if self.encoding == Encoding::Utf16Le {
                        u16::from_le_bytes([data[end - 2], data[end - 1]])
                    } else {
                        u16::from_be_bytes([data[end - 2], data[end - 1]])
                    };
                    if (0xd800..=0xdbff).contains(&word) || word == 13 {
                        end -= 2;
                    }
                }
            }
            Encoding::Utf8 | Encoding::Utf8Bom => {
                // Keep incomplete trailing UTF-8 sequence or lone CR for the next chunk.
                let mut back = 0usize;
                while back < 4 && end > 0 && (data[end - 1] & 0xc0) == 0x80 {
                    end -= 1;
                    back += 1;
                }
                if end > 0 && data[end - 1] >= 0xc0 {
                    let lead = data[end - 1];
                    let expected = if lead & 0xe0 == 0xc0 {
                        2
                    } else if lead & 0xf0 == 0xe0 {
                        3
                    } else if lead & 0xf8 == 0xf0 {
                        4
                    } else {
                        1
                    };
                    if back + 1 < expected {
                        end -= 1;
                    } else {
                        end += back;
                    }
                } else {
                    end += back;
                }
                if end > 0 && data[end - 1] == b'\r' {
                    end -= 1;
                }
            }
            Encoding::Latin1 => {
                if end > 0 && data[end - 1] == b'\r' {
                    end -= 1;
                }
            }
        }
        end
    }

    fn align_carry_start(&self, data: &[u8], requested: usize) -> usize {
        let mut start = requested.min(data.len());
        match self.encoding {
            Encoding::Utf16Le | Encoding::Utf16Be => {
                start -= start % 2;
                if start + 1 < data.len() {
                    let word = if self.encoding == Encoding::Utf16Le {
                        u16::from_le_bytes([data[start], data[start + 1]])
                    } else {
                        u16::from_be_bytes([data[start], data[start + 1]])
                    };
                    if (0xdc00..=0xdfff).contains(&word) {
                        start = (start + 2).min(data.len());
                    }
                }
            }
            Encoding::Utf8 | Encoding::Utf8Bom => {
                while start < data.len() && (data[start] & 0xc0) == 0x80 {
                    start += 1;
                }
            }
            Encoding::Latin1 => {}
        }
        start
    }

    fn find_regex_with_progress(
        &mut self,
        pattern: &str,
        start: u64,
        options: crate::search::SearchOptions,
        cancelled: impl Fn() -> bool,
        mut on_progress: impl FnMut(u64, u64),
    ) -> io::Result<Option<(u64, usize)>> {
        let compiled = crate::search::CompiledQuery::compile(pattern, options)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        let utf16 = matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be);
        let mut pos = start.max(self.bom).min(self.len);
        if utf16 && (pos - self.bom) % 2 != 0 {
            pos += 1;
        }
        let chunk_bytes: u64 = 1024 * 1024;
        let carry_bytes: usize = 64 * 1024;
        let mut buffer = Vec::with_capacity(chunk_bytes as usize + carry_bytes);
        self.file.seek(SeekFrom::Start(pos))?;

        while pos < self.len {
            if cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Search cancelled",
                ));
            }
            let carried = buffer.len();
            let read = (&mut self.file)
                .take((self.len - pos).min(chunk_bytes))
                .read_to_end(&mut buffer)?;
            if read == 0 {
                break;
            }
            let next_pos = pos + read as u64;
            let at_eof = next_pos >= self.len;
            let valid_len = self.trim_chunk_end(&buffer, at_eof);
            let slice = &buffer[..valid_len];
            let base = pos - carried as u64;

            let (norm_cow, identity) = decode_chunk_for_regex(slice, self.encoding)?;
            let hits = compiled.find_all(&norm_cow);
            if let Some(first_hit) = hits.first() {
                let (raw_start, raw_end) = if identity {
                    (first_hit.byte_start, first_hit.byte_end)
                } else {
                    let mapped = map_norm_offsets_to_raw(
                        slice,
                        self.encoding,
                        &[first_hit.byte_start, first_hit.byte_end],
                    );
                    (mapped[0], mapped[1])
                };
                return Ok(Some((
                    base + raw_start as u64,
                    raw_end.saturating_sub(raw_start).max(1),
                )));
            }

            pos = next_pos;
            on_progress(pos, self.len);
            let keep_from = if valid_len < buffer.len() {
                let target = valid_len.saturating_sub(carry_bytes);
                self.align_carry_start(&buffer[..valid_len], target)
            } else {
                let target = buffer.len().saturating_sub(carry_bytes);
                self.align_carry_start(&buffer, target)
            };
            buffer.copy_within(keep_from.., 0);
            buffer.truncate(buffer.len() - keep_from);
        }
        Ok(None)
    }

    fn find_all_regex_with_progress(
        &mut self,
        pattern: &str,
        options: crate::search::SearchOptions,
        max_results: usize,
        cancelled: impl Fn() -> bool,
        mut on_progress: impl FnMut(u64, usize),
    ) -> io::Result<LargeSearchAll> {
        let compiled = crate::search::CompiledQuery::compile(pattern, options)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        let mut pos = self.bom.min(self.len);
        let chunk_bytes: u64 = 1024 * 1024;
        let carry_bytes: usize = 64 * 1024;
        let mut buffer = Vec::with_capacity(chunk_bytes as usize + carry_bytes);
        let mut matches = Vec::new();
        let mut total = 0usize;
        let mut last_match_end: u64 = 0;
        self.file.seek(SeekFrom::Start(pos))?;

        while pos < self.len {
            if cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Search cancelled",
                ));
            }
            let carried = buffer.len();
            let read = (&mut self.file)
                .take((self.len - pos).min(chunk_bytes))
                .read_to_end(&mut buffer)?;
            if read == 0 {
                break;
            }
            let next_pos = pos + read as u64;
            let at_eof = next_pos >= self.len;
            let valid_len = self.trim_chunk_end(&buffer, at_eof);
            let slice = &buffer[..valid_len];
            let base = pos - carried as u64;

            let (norm_cow, identity) = decode_chunk_for_regex(slice, self.encoding)?;
            let hits = compiled.find_all(&norm_cow);
            if !hits.is_empty() {
                let raw_pairs: Vec<(usize, usize)> = if identity {
                    hits.iter().map(|m| (m.byte_start, m.byte_end)).collect()
                } else {
                    let mut targets = Vec::with_capacity(hits.len() * 2);
                    for m in &hits {
                        targets.push(m.byte_start);
                        targets.push(m.byte_end);
                    }
                    let mapped = map_norm_offsets_to_raw(slice, self.encoding, &targets);
                    mapped.chunks_exact(2).map(|c| (c[0], c[1])).collect()
                };
                for (raw_start, raw_end) in raw_pairs {
                    let candidate = base + raw_start as u64;
                    let raw_len = raw_end.saturating_sub(raw_start);
                    if candidate >= last_match_end {
                        total += 1;
                        last_match_end = candidate + raw_len.max(1) as u64;
                        if matches.len() < max_results {
                            let snippet =
                                self.snippet_from_buffer(slice, raw_start, raw_len.min(120));
                            matches.push(LargeMatch {
                                offset: candidate,
                                snippet,
                            });
                        }
                    }
                }
            }

            pos = next_pos;
            on_progress(pos, total);
            let keep_from = if valid_len < buffer.len() {
                let target = valid_len.saturating_sub(carry_bytes);
                self.align_carry_start(&buffer[..valid_len], target)
            } else {
                let target = buffer.len().saturating_sub(carry_bytes);
                self.align_carry_start(&buffer, target)
            };
            buffer.copy_within(keep_from.., 0);
            buffer.truncate(buffer.len() - keep_from);
        }

        Ok(LargeSearchAll {
            truncated: total > matches.len(),
            matches,
            total,
        })
    }
}

fn find_earliest(
    finders: &[(memchr::memmem::Finder<'_>, usize)],
    haystack: &[u8],
) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for &(ref finder, pat_len) in finders {
        if let Some(pos) = finder.find(haystack) {
            if best.is_none_or(|(best_pos, _)| pos < best_pos) {
                best = Some((pos, pat_len));
            }
        }
    }
    best
}

fn decode_chunk_for_regex(
    raw: &[u8],
    enc: Encoding,
) -> io::Result<(std::borrow::Cow<'_, str>, bool)> {
    if matches!(enc, Encoding::Utf8 | Encoding::Utf8Bom) && !raw.contains(&b'\r') {
        if let Ok(valid) = std::str::from_utf8(raw) {
            return Ok((std::borrow::Cow::Borrowed(valid), true));
        }
    }
    let decoded = normalize(decode_large_slice(raw, enc)?);
    Ok((std::borrow::Cow::Owned(decoded), false))
}

fn map_norm_offsets_to_raw(raw: &[u8], enc: Encoding, targets: &[usize]) -> Vec<usize> {
    let mut out = vec![raw.len(); targets.len()];
    if targets.is_empty() {
        return out;
    }
    let mut t_idx = 0usize;
    let mut ri = 0usize;
    let mut ni = 0usize;

    let flush = |t_idx: &mut usize, ni: usize, ri: usize, out: &mut [usize]| {
        while *t_idx < targets.len() && targets[*t_idx] <= ni {
            out[*t_idx] = ri;
            *t_idx += 1;
        }
    };

    flush(&mut t_idx, 0, 0, &mut out);
    match enc {
        Encoding::Utf8 | Encoding::Utf8Bom => {
            while ri < raw.len() && t_idx < targets.len() {
                let (step_raw, step_norm) = match std::str::from_utf8(&raw[ri..]) {
                    Ok(valid) => {
                        let ch = valid.chars().next().unwrap();
                        if ch == '\r' {
                            let step = 1 + usize::from(raw.get(ri + 1) == Some(&b'\n'));
                            (step, 1)
                        } else {
                            (ch.len_utf8(), ch.len_utf8())
                        }
                    }
                    Err(err) => {
                        let ok = err.valid_up_to();
                        if ok > 0 {
                            let ch = std::str::from_utf8(&raw[ri..ri + ok])
                                .unwrap()
                                .chars()
                                .next()
                                .unwrap();
                            if ch == '\r' {
                                let step = 1 + usize::from(raw.get(ri + 1) == Some(&b'\n'));
                                (step, 1)
                            } else {
                                (ch.len_utf8(), ch.len_utf8())
                            }
                        } else {
                            let ch = raw[ri] as char;
                            if ch == '\r' {
                                let step = 1 + usize::from(raw.get(ri + 1) == Some(&b'\n'));
                                (step, 1)
                            } else {
                                (1, ch.len_utf8())
                            }
                        }
                    }
                };
                ri += step_raw;
                ni += step_norm;
                flush(&mut t_idx, ni, ri, &mut out);
            }
        }
        Encoding::Latin1 => {
            while ri < raw.len() && t_idx < targets.len() {
                let b = raw[ri];
                if b == b'\r' {
                    ri += 1 + usize::from(raw.get(ri + 1) == Some(&b'\n'));
                    ni += 1;
                } else {
                    ri += 1;
                    ni += (b as char).len_utf8();
                }
                flush(&mut t_idx, ni, ri, &mut out);
            }
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            let word = |slice: &[u8]| {
                if enc == Encoding::Utf16Le {
                    u16::from_le_bytes([slice[0], slice[1]])
                } else {
                    u16::from_be_bytes([slice[0], slice[1]])
                }
            };
            while ri + 1 < raw.len() && t_idx < targets.len() {
                let w0 = word(&raw[ri..ri + 2]);
                if w0 == 13 {
                    let is_crlf = ri + 3 < raw.len() && word(&raw[ri + 2..ri + 4]) == 10;
                    ri += if is_crlf { 4 } else { 2 };
                    ni += 1;
                } else if (0xd800..=0xdbff).contains(&w0) && ri + 3 < raw.len() {
                    let w1 = word(&raw[ri + 2..ri + 4]);
                    if (0xdc00..=0xdfff).contains(&w1) {
                        ri += 4;
                        ni += 4; // Supplementary plane UTF-8 is always 4 bytes.
                    } else {
                        ri += 2;
                        ni += 3; // U+FFFD
                    }
                } else {
                    let ch = char::from_u32(u32::from(w0)).unwrap_or('\u{FFFD}');
                    ri += 2;
                    ni += ch.len_utf8();
                }
                flush(&mut t_idx, ni, ri, &mut out);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn encoding_and_newlines_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt");
        fs::write(&path, [0xff, 0xfe, b'a', 0, 13, 0, 10, 0, b'b', 0]).unwrap();
        let Opened::Text {
            text,
            format,
            stamp,
        } = open(&path).unwrap()
        else {
            panic!()
        };
        assert_eq!(text, "a\nb");
        assert_eq!(format.label(), "UTF-16 LE");
        assert_eq!(format.eol_label(), "CRLF");
        save(&path, &text, format, Some(&stamp)).unwrap();
        assert_eq!(
            fs::read(path).unwrap(),
            [0xff, 0xfe, b'a', 0, 13, 0, 10, 0, b'b', 0]
        );
    }
    #[test]
    fn changed_file_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x");
        fs::write(&path, "old").unwrap();
        let Opened::Text { stamp, .. } = open(&path).unwrap() else {
            panic!()
        };
        fs::write(&path, "new contents").unwrap();
        assert!(save(&path, "ours", FileFormat::default(), Some(&stamp)).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "new contents");
    }
    #[test]
    fn large_page_and_search_cross_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x");
        let mut bytes = vec![b'a'; LARGE_FILE_BYTES as usize + 1];
        let at = PAGE_BYTES as usize - 2;
        bytes[at..at + 4].copy_from_slice("😀".as_bytes());
        fs::write(&path, bytes).unwrap();
        let Opened::Large(mut file) = open(&path).unwrap() else {
            panic!()
        };
        let first = file.page(0).unwrap();
        let second = file.page(first.end).unwrap();
        assert_eq!(first.end, at as u64);
        assert_eq!(second.start, first.end);
        assert!(second.text.starts_with('😀'));
        assert_eq!(file.find("a😀a", 0, || false).unwrap(), Some(at as u64 - 1));
    }
    #[test]
    fn rejects_binary_and_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x");
        for bytes in [&b"a\0b"[..], &b"\xff"[..]] {
            fs::write(&path, bytes).unwrap();
            assert!(open(&path).is_err());
        }
    }
    #[test]
    fn utf16_pages_preserve_surrogates_and_crlf() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x");
        let mut bytes = vec![0xff, 0xfe];
        for _ in 0..(PAGE_BYTES / 2 - 1) {
            bytes.extend_from_slice(&[b'a', 0]);
        }
        for word in "😀\r\nnext".encode_utf16() {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes.resize(LARGE_FILE_BYTES as usize + 2, 0);
        // Fill the tail with valid UTF-16 text rather than NUL characters.
        let tail = 2 + PAGE_BYTES as usize - 2 + "😀\r\nnext".encode_utf16().count() * 2;
        for pair in bytes[tail..].chunks_exact_mut(2) {
            pair.copy_from_slice(&[b'a', 0]);
        }
        fs::write(&path, bytes).unwrap();
        let Opened::Large(mut file) = open(&path).unwrap() else {
            panic!()
        };
        let first = file.page(0).unwrap();
        let second = file.page(first.end).unwrap();
        assert_eq!(first.end, PAGE_BYTES);
        assert!(second.text.starts_with("😀\nnext"));
        assert_eq!(
            file.find("😀\r\nnext", 0, || false).unwrap(),
            Some(first.end)
        );
    }
    #[test]
    fn large_find_all_supports_case_insensitive_search_and_snippets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.xml");
        let mut bytes = vec![b' '; LARGE_FILE_BYTES as usize + 64];
        bytes[100..118].copy_from_slice(b"<item>Alpha</item>");
        let mid = 2 * 1024 * 1024;
        bytes[mid..mid + 18].copy_from_slice(b"<item>ALPHA</item>");
        fs::write(&path, bytes).unwrap();
        let Opened::Large(mut file) = open(&path).unwrap() else {
            panic!()
        };
        let insensitive = file
            .find_all_with_progress(
                "alpha",
                crate::search::SearchOptions {
                    match_case: false,
                    regex: false,
                },
                10,
                || false,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(insensitive.total, 2);
        assert_eq!(insensitive.matches.len(), 2);
        assert_eq!(insensitive.matches[0].offset, 106);
        assert_eq!(insensitive.matches[1].offset, mid as u64 + 6);
        assert!(insensitive.matches[0].snippet.contains("Alpha"));

        let sensitive = file
            .find_all_with_progress(
                "ALPHA",
                crate::search::SearchOptions {
                    match_case: true,
                    regex: false,
                },
                10,
                || false,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(sensitive.total, 1);
        assert_eq!(sensitive.matches[0].offset, mid as u64 + 6);

        let regex_all = file
            .find_all_with_progress(
                r"<item>alpha</item>",
                crate::search::SearchOptions {
                    match_case: false,
                    regex: true,
                },
                10,
                || false,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(regex_all.total, 2);
        assert_eq!(regex_all.matches[0].offset, 100);
        assert_eq!(regex_all.matches[1].offset, mid as u64);
    }

    #[test]
    fn large_file_supports_multiline_block_and_regex_across_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blocks.json");
        let mut bytes = vec![b' '; LARGE_FILE_BYTES as usize + 128];
        // Put CRLF early so file EOL is detected as CRLF.
        bytes[0..2].copy_from_slice(b"\r\n");
        let block_crlf = b"  }\r\n]\r\n\r\n[\r\n  {";
        // Place a block right across the 1 MiB chunk boundary!
        let cross = 1024 * 1024 - 6;
        bytes[cross..cross + block_crlf.len()].copy_from_slice(block_crlf);
        fs::write(&path, bytes).unwrap();

        let Opened::Large(mut file) = open(&path).unwrap() else {
            panic!()
        };
        let block_lf = "  }\n]\n\n[\n  {";
        let lit = file
            .find_with_progress(
                block_lf,
                0,
                crate::search::SearchOptions {
                    match_case: true,
                    regex: false,
                },
                || false,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(lit, Some((cross as u64, block_crlf.len())));

        let re = file
            .find_with_progress(
                r"\}\n\]\n\n\[\n\s+\{",
                0,
                crate::search::SearchOptions {
                    match_case: true,
                    regex: true,
                },
                || false,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(re, Some(((cross + 2) as u64, block_crlf.len() - 2)));
    }
}
