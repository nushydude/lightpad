//! File decoding, newline preservation, and bounded read-only access to large files.
//!
//! Editable files are limited to 8 MiB. Large-file offsets refer to bytes in the
//! original file (including any BOM); pages contain at most 256 KiB of source data.
//! Every encoding that can be edited can also be paged.
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use windows_sys::Win32::{
    Foundation::{
        ERROR_CALL_NOT_IMPLEMENTED, ERROR_HANDLE_EOF, ERROR_INVALID_FUNCTION,
        ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, FILETIME, INVALID_HANDLE_VALUE,
    },
    Security::{
        DACL_SECURITY_INFORMATION, GetFileSecurityW, GetSecurityDescriptorControl,
        SE_DACL_AUTO_INHERIT_REQ, SE_DACL_AUTO_INHERITED, SetFileSecurityW,
        SetSecurityDescriptorControl,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_ENCRYPTED,
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_ATTRIBUTE_SYSTEM,
        FILE_BASIC_INFO, FILE_DISPOSITION_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
        FileBasicInfo, FileDispositionInfo, FindClose, FindFirstStreamW, FindNextStreamW,
        FindStreamInfoStandard, GetFileInformationByHandle, SetFileInformationByHandle,
        WIN32_FIND_STREAM_DATA,
    },
};

use crate::editor::wide;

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
    #[cfg(test)]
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
        if (upper_start.starts_with("SELECT ")
            && trimmed
                .split_ascii_whitespace()
                .skip(1)
                .any(|w| w.eq_ignore_ascii_case("FROM")))
            || upper_start.starts_with("CREATE TABLE")
            || upper_start.starts_with("INSERT INTO")
            || (upper_start.starts_with("UPDATE ")
                && trimmed
                    .split_ascii_whitespace()
                    .skip(1)
                    .any(|w| w.eq_ignore_ascii_case("SET")))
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
pub enum Encoding {
    #[default]
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    Windows1252,
    Latin1,
}
impl Encoding {
    #[cfg_attr(not(test), allow(dead_code))]
    pub const ALL: [Self; 6] = [
        Self::Utf8,
        Self::Utf8Bom,
        Self::Utf16Le,
        Self::Utf16Be,
        Self::Windows1252,
        Self::Latin1,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf8Bom => "UTF-8 BOM",
            Self::Utf16Le => "UTF-16 LE",
            Self::Utf16Be => "UTF-16 BE",
            Self::Windows1252 => "Windows-1252",
            Self::Latin1 => "ISO-8859-1",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Eol {
    #[default]
    Lf,
    CrLf,
    Cr,
}
impl Eol {
    #[cfg_attr(not(test), allow(dead_code))]
    pub const ALL: [Self; 3] = [Self::CrLf, Self::Lf, Self::Cr];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Lf => "LF",
            Self::CrLf => "CRLF",
            Self::Cr => "CR",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct FileFormat {
    encoding: Encoding,
    eol: Eol,
    /// The file also has other line endings, which a save rewrites as `eol`.
    #[serde(default)]
    mixed_eol: bool,
    /// UTF-16 that was opened without a BOM and is saved without one.
    #[serde(default)]
    no_bom: bool,
    /// The file has characters the editor could not load as they are, so a save changes them.
    #[serde(default)]
    altered_on_load: bool,
}
impl FileFormat {
    #[cfg_attr(not(test), allow(dead_code))]
    pub const fn new(encoding: Encoding, eol: Eol) -> Self {
        Self {
            encoding,
            eol,
            mixed_eol: false,
            no_bom: false,
            altered_on_load: false,
        }
    }
    #[cfg_attr(not(test), allow(dead_code))]
    pub const fn encoding(self) -> Encoding {
        self.encoding
    }
    #[cfg_attr(not(test), allow(dead_code))]
    pub const fn eol(self) -> Eol {
        self.eol
    }
    #[cfg_attr(not(test), allow(dead_code))]
    pub const fn with_encoding(self, encoding: Encoding) -> Self {
        Self { encoding, ..self }
    }
    #[cfg_attr(not(test), allow(dead_code))]
    pub const fn with_eol(self, eol: Eol) -> Self {
        Self {
            eol,
            mixed_eol: false,
            ..self
        }
    }
    pub const fn mixed_eol(self) -> bool {
        self.mixed_eol
    }
    pub const fn altered_on_load(self) -> bool {
        self.altered_on_load
    }
    /// The format of a file just written in this one.
    pub const fn saved(self) -> Self {
        Self {
            mixed_eol: false,
            no_bom: self.no_bom && matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be),
            altered_on_load: false,
            ..self
        }
    }
    pub const fn label(self) -> &'static str {
        self.encoding.label()
    }
    pub const fn eol_label(self) -> &'static str {
        match (self.mixed_eol, self.eol) {
            (false, eol) => eol.label(),
            (true, Eol::Lf) => "LF (mixed)",
            (true, Eol::CrLf) => "CRLF (mixed)",
            (true, Eol::Cr) => "CR (mixed)",
        }
    }
}
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextStats {
    pub words: usize,
    pub chars: usize,
    pub utf16_units: usize,
    pub lines: usize,
    pub non_whitespace_chars: usize,
}
/// Computes word, character, UTF-16 code-unit, and line counts in a single zero-allocation pass.
#[cfg_attr(not(test), allow(dead_code))]
pub fn count_text_stats(text: &str) -> TextStats {
    if text.is_empty() {
        return TextStats::default();
    }
    let mut words = 0usize;
    let mut chars = 0usize;
    let mut utf16_units = 0usize;
    let mut lines = 1usize;
    let mut non_whitespace_chars = 0usize;
    let mut in_word = false;
    let mut prev_cr = false;

    for ch in text.chars() {
        chars += 1;
        utf16_units += ch.len_utf16();
        if ch == '\r' {
            lines += 1;
            prev_cr = true;
        } else {
            if ch == '\n' && !prev_cr {
                lines += 1;
            }
            prev_cr = false;
        }
        if ch.is_whitespace() {
            in_word = false;
        } else {
            non_whitespace_chars += 1;
            if !in_word {
                words += 1;
                in_word = true;
            }
        }
    }

    TextStats {
        words,
        chars,
        utf16_units,
        lines,
        non_whitespace_chars,
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
}
/// Whether `path` is definitely gone. Unreachable shares also report `NotFound`, so this
/// accepts only "file not found" and "path not found".
pub fn is_deleted(path: &Path) -> bool {
    fs::metadata(path).is_err_and(|err| matches!(err.raw_os_error(), Some(2 | 3)))
}

impl Stamp {
    /// Matches no file on disk, so saving against it can only create one.
    const MISSING: Self = Self {
        len: u64::MAX,
        modified: None,
    };

    /// The state of `path` to show or confirm to the user, including "no such file".
    pub fn observed(path: &Path) -> Self {
        Self::read(path).unwrap_or(Self::MISSING)
    }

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
    /// The last bytes before `len`, to tell a file that grew from another one in its place.
    tail: Vec<u8>,
}
/// What a view shows of a file that may be growing.
pub struct FollowFrom {
    len: u64,
    encoding: Encoding,
    bom: u64,
    format: FileFormat,
    tail: Vec<u8>,
    start: u64,
    end: u64,
    to_end: bool,
}
pub enum Followed {
    Unchanged,
    /// The file was replaced or cut short, but the view stays on the old text.
    Restarted,
    Grown {
        file: LargeFile,
        /// The page to show now, if the view changes.
        page: Option<Page>,
        restarted: bool,
    },
}
#[derive(Clone)]
pub struct Page {
    pub start: u64,
    pub end: u64,
    pub text: String,
    pub had_invalid_utf8: bool,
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
fn detect_bom(bytes: &[u8]) -> Option<(Encoding, usize)> {
    if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
        Some((Encoding::Utf8Bom, 3))
    } else if bytes.starts_with(&[0xff, 0xfe]) {
        Some((Encoding::Utf16Le, 2))
    } else if bytes.starts_with(&[0xfe, 0xff]) {
        Some((Encoding::Utf16Be, 2))
    } else {
        None
    }
}
fn encoding(bytes: &[u8]) -> (Encoding, usize) {
    detect_bom(bytes).unwrap_or((Encoding::Utf8, 0))
}
const WIN1252_HIGH: [char; 32] = [
    '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{FFFD}', '\u{017D}', '\u{FFFD}',
    '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{FFFD}', '\u{017E}', '\u{0178}',
];

fn decode_windows1252_byte(b: u8) -> char {
    if (0x80..=0x9f).contains(&b) {
        WIN1252_HIGH[(b - 0x80) as usize]
    } else {
        b as char
    }
}

fn encode_windows1252_char(ch: char) -> Option<u8> {
    let code = ch as u32;
    if code <= 0x7f || (0xa0..=0xff).contains(&code) {
        return Some(code as u8);
    }
    if ch == '\u{FFFD}' {
        return None;
    }
    WIN1252_HIGH
        .iter()
        .position(|&mapped| mapped == ch)
        .map(|idx| 0x80 + idx as u8)
}

fn encode_latin1_char(ch: char) -> Option<u8> {
    u8::try_from(ch as u32).ok()
}

/// Counts characters in `text` that cannot be represented losslessly in `encoding`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn count_unrepresentable_chars(text: &str, encoding: Encoding) -> usize {
    match encoding {
        Encoding::Utf8 | Encoding::Utf8Bom | Encoding::Utf16Le | Encoding::Utf16Be => 0,
        Encoding::Latin1 => text
            .chars()
            .filter(|&c| encode_latin1_char(c).is_none())
            .count(),
        Encoding::Windows1252 => text
            .chars()
            .filter(|&c| encode_windows1252_char(c).is_none())
            .count(),
    }
}

fn decode(bytes: &[u8], enc: Encoding) -> io::Result<String> {
    let text = decode_with_nuls(bytes, enc)?;
    if text.contains('\0') {
        return Err(invalid("Binary files are not supported"));
    }
    Ok(text)
}

fn decode_with_nuls(bytes: &[u8], enc: Encoding) -> io::Result<String> {
    Ok(match enc {
        Encoding::Utf8 | Encoding::Utf8Bom => std::str::from_utf8(bytes)
            .map_err(|_| invalid("File is not valid UTF-8"))?
            .to_owned(),
        Encoding::Latin1 => bytes.iter().map(|&b| b as char).collect(),
        Encoding::Windows1252 => bytes.iter().map(|&b| decode_windows1252_byte(b)).collect(),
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
    })
}

/// The length of `bytes` without a character that is cut off at the end.
fn whole_chars(bytes: &[u8], enc: Encoding) -> usize {
    let len = bytes.len();
    match enc {
        Encoding::Utf8 | Encoding::Utf8Bom => {
            for at in (len.saturating_sub(3)..len).rev() {
                let expected = match bytes[at] {
                    0x80..=0xbf => continue,
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf4 => 4,
                    _ => 1,
                };
                return if at + expected > len { at } else { len };
            }
            len
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            let even = len - len % 2;
            if even >= 2 && (0xd800..=0xdbff).contains(&utf16_word(&bytes[even - 2..even], enc)) {
                even - 2
            } else {
                even
            }
        }
        Encoding::Windows1252 | Encoding::Latin1 => len,
    }
}

fn decode_large_slice(bytes: &[u8], enc: Encoding) -> io::Result<(String, bool)> {
    match decode_with_nuls(bytes, enc) {
        Ok(text) => Ok((text, false)),
        Err(_) if matches!(enc, Encoding::Utf8 | Encoding::Utf8Bom) => {
            // Large files whose initial sample was valid UTF-8 may contain invalid UTF-8
            // bytes deeper in the file; replace invalid sequences honestly with U+FFFD and
            // flag `had_invalid_utf8` so the UI can surface the encoding ambiguity.
            Ok((String::from_utf8_lossy(bytes).into_owned(), true))
        }
        Err(_) if matches!(enc, Encoding::Utf16Le | Encoding::Utf16Be) => {
            // Unpaired surrogates are shown in the same way. They are not flagged, as another
            // encoding would not read the page any better.
            let words: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|word| utf16_word(word, enc))
                .collect();
            Ok((String::from_utf16_lossy(&words), false))
        }
        Err(err) => Err(err),
    }
}

fn parse_declared_charset_name(name: &str) -> Option<Encoding> {
    match name.trim().to_ascii_lowercase().as_str() {
        "windows-1252" | "cp1252" | "x-cp1252" => Some(Encoding::Windows1252),
        "iso-8859-1" | "iso_8859-1" | "latin1" | "latin-1" => Some(Encoding::Latin1),
        _ => None,
    }
}

fn extract_attr_value<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let attr_bytes = attr.as_bytes();
    let mut i = 0;
    while i + attr_bytes.len() < bytes.len() {
        let boundary = i == 0
            || bytes[i - 1].is_ascii_whitespace()
            || matches!(bytes[i - 1], b';' | b'"' | b'\'');
        if boundary && bytes[i..i + attr_bytes.len()].eq_ignore_ascii_case(attr_bytes) {
            let mut j = i + attr_bytes.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) == Some(&b'=') {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j >= bytes.len() {
                    return None;
                }
                if matches!(bytes[j], b'"' | b'\'') {
                    let quote = bytes[j];
                    let start = j + 1;
                    if let Some(rel_end) = bytes[start..].iter().position(|&b| b == quote) {
                        return Some(&tag[start..start + rel_end]);
                    }
                } else {
                    let start = j;
                    let mut end = start;
                    while end < bytes.len()
                        && !bytes[end].is_ascii_whitespace()
                        && !matches!(bytes[end], b';' | b'>' | b'"' | b'\'' | b'/')
                    {
                        end += 1;
                    }
                    if end > start {
                        return Some(&tag[start..end]);
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn sniff_declared_encoding(sample: &[u8]) -> Option<Encoding> {
    let limit = sample.len().min(1024);
    let head = &sample[..limit];
    if head.contains(&0) {
        return None;
    }
    // Convert ASCII bytes losslessly and replace non-ASCII bytes with space so
    // structural tag scanning never panics on UTF-8 boundaries.
    let ascii: String = head
        .iter()
        .map(|&b| if b.is_ascii() { b as char } else { ' ' })
        .collect();
    let trimmed = ascii.trim_start_matches(|c: char| c.is_ascii_whitespace());

    // 1. XML declaration: `<?xml ... encoding="..." ?>`
    if trimmed.len() >= 6
        && trimmed.as_bytes()[..5].eq_ignore_ascii_case(b"<?xml")
        && trimmed.as_bytes()[5].is_ascii_whitespace()
    {
        if let Some(end) = trimmed.find("?>") {
            if let Some(val) = extract_attr_value(&trimmed[5..end], "encoding") {
                return parse_declared_charset_name(val);
            }
        }
        return None;
    }

    // 2. CSS `@charset "...";`
    if trimmed.len() >= 9
        && trimmed.as_bytes()[..8].eq_ignore_ascii_case(b"@charset")
        && trimmed.as_bytes()[8].is_ascii_whitespace()
    {
        let rest = trimmed[8..].trim_start_matches(|c: char| c.is_ascii_whitespace());
        let quote = rest.as_bytes().first().copied()?;
        if matches!(quote, b'"' | b'\'') {
            if let Some(end) = rest[1..].find(quote as char) {
                return parse_declared_charset_name(&rest[1..1 + end]);
            }
        }
        return None;
    }

    // 3. HTML `<meta ... charset=...>` (only for markup documents starting with `<`)
    if trimmed.starts_with('<') {
        let lower_head = trimmed.to_ascii_lowercase();
        let looks_like_html = lower_head.starts_with("<!doctype")
            || lower_head.starts_with("<html")
            || lower_head.starts_with("<head")
            || lower_head.starts_with("<meta");
        if looks_like_html {
            let mut pos = 0;
            while let Some(rel) = lower_head[pos..].find("<meta") {
                let tag_start = pos + rel + 5;
                if trimmed
                    .as_bytes()
                    .get(tag_start)
                    .is_some_and(u8::is_ascii_whitespace)
                {
                    if let Some(rel_end) = trimmed[tag_start..].find('>') {
                        let tag_body = &trimmed[tag_start..tag_start + rel_end];
                        if let Some(val) = extract_attr_value(tag_body, "charset") {
                            if let Some(enc) = parse_declared_charset_name(val) {
                                return Some(enc);
                            }
                        }
                        pos = tag_start + rel_end + 1;
                        continue;
                    }
                }
                pos = tag_start;
            }
        }
    }

    None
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
/// The most common line ending of `text`, or the first of equally common ones, and whether
/// there are others.
fn detect_eol(text: &str) -> (Eol, bool) {
    let bytes = text.as_bytes();
    let ending_at = |at: usize| match bytes[at] {
        b'\n' => Eol::Lf,
        _ if bytes.get(at + 1) == Some(&b'\n') => Eol::CrLf,
        _ => Eol::Cr,
    };
    let Some(first) = memchr::memchr2(b'\r', b'\n', bytes).map(ending_at) else {
        return (Eol::Lf, false);
    };
    let (mut crlf, mut cr) = (0, 0);
    for at in memchr::memchr_iter(b'\r', bytes) {
        match ending_at(at) {
            Eol::CrLf => crlf += 1,
            _ => cr += 1,
        }
    }
    let lf = memchr::memchr_iter(b'\n', bytes).count() - crlf;
    let counts = [(Eol::Lf, lf), (Eol::CrLf, crlf), (Eol::Cr, cr)];
    let most = lf.max(crlf).max(cr);
    let eol = if counts.contains(&(first, most)) {
        first
    } else {
        counts
            .into_iter()
            .find(|&(_, count)| count == most)
            .map_or(first, |(eol, _)| eol)
    };
    (eol, most < lf + crlf + cr)
}

/// Whether RichEdit changes `text`, whichever message loads it: U+2028 becomes a vertical tab,
/// U+2029 a line break, and U+0007, U+FDD0..=U+FDEF and U+FFF9..=U+FFFF become spaces.
fn is_altered_on_load(text: &str) -> bool {
    let bytes = text.as_bytes();
    memchr::memchr3_iter(0x07, 0xe2, 0xef, bytes).any(|at| {
        matches!(
            bytes[at..],
            [0x07, ..]
                | [0xe2, 0x80, 0xa8 | 0xa9, ..]
                | [0xef, 0xb7, 0x90..=0xaf, ..]
                | [0xef, 0xbf, 0xb9..=0xbf, ..]
        )
    })
}

/// The format of a file opened as `encoding`, after skipping `bom` bytes.
fn opened_format(text: &str, encoding: Encoding, bom: usize) -> FileFormat {
    let (eol, mixed_eol) = detect_eol(text);
    FileFormat {
        encoding,
        eol,
        mixed_eol,
        no_bom: bom == 0 && matches!(encoding, Encoding::Utf16Le | Encoding::Utf16Be),
        altered_on_load: is_altered_on_load(text),
    }
}
#[cfg(test)]
pub fn open(path: &Path) -> io::Result<Opened> {
    open_with_progress(path, || false, |_, _| {})
}

#[cfg(test)]
pub fn open_with_progress(
    path: &Path,
    cancelled: impl Fn() -> bool,
    on_progress: impl FnMut(u64, u64),
) -> io::Result<Opened> {
    open_with_encoding(path, None, cancelled, on_progress)
}

fn forced_encoding_and_bom(prefix: &[u8], forced: Encoding) -> (Encoding, usize) {
    let bom = match forced {
        Encoding::Utf8 | Encoding::Utf8Bom if prefix.starts_with(&[0xef, 0xbb, 0xbf]) => 3,
        Encoding::Utf16Le if prefix.starts_with(&[0xff, 0xfe]) => 2,
        Encoding::Utf16Be if prefix.starts_with(&[0xfe, 0xff]) => 2,
        _ => 0,
    };
    (forced, bom)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenEncodingHint {
    LegacySingleByte,
    BomlessUtf16 { suggested: Encoding },
}

/// Whether `sample` is valid UTF-8, allowing for a character cut off by truncation.
fn is_utf8_sample(sample: &[u8], truncated: bool) -> bool {
    match std::str::from_utf8(sample) {
        Ok(_) => true,
        Err(err) => truncated && err.error_len().is_none(),
    }
}

/// Tells 8-bit text with stray NULs from UTF-16, where few byte pairs are both text.
/// Japanese UTF-16 comes closest (hiragana is 0x30 plus a printable byte), but it is not
/// valid UTF-8, so only valid UTF-8 gets the looser limit.
fn is_single_byte_text(sample: &[u8], truncated: bool) -> bool {
    let utf8 = is_utf8_sample(sample, truncated);
    let is_text = |b: u8| {
        b.is_ascii_graphic() || matches!(b, b' ' | b'\t' | b'\r' | b'\n') || (utf8 && b >= 0x80)
    };
    let text_pairs = sample
        .chunks_exact(2)
        .filter(|pair| is_text(pair[0]) && is_text(pair[1]))
        .count();
    text_pairs * 4 > sample.len() / 2 * if utf8 { 2 } else { 3 }
}

fn score_utf16_candidate(sample: &[u8], enc: Encoding, truncated: bool) -> Option<usize> {
    let mut slice = &sample[..sample.len() - (sample.len() % 2)];
    if slice.is_empty() {
        return None;
    }
    if truncated && slice.len() >= 2 {
        let last = utf16_word(&slice[slice.len() - 2..], enc);
        if (0xd800..=0xdbff).contains(&last) {
            slice = &slice[..slice.len() - 2];
        }
    }
    if slice.is_empty() {
        return None;
    }
    let text = decode(slice, enc).ok()?;
    let mut total = 0usize;
    let mut printable_ascii = 0usize;
    let mut bad_ctrl = 0usize;
    for ch in text.chars() {
        total += 1;
        if ch.is_ascii_graphic() || matches!(ch, ' ' | '\t' | '\r' | '\n') {
            printable_ascii += 1;
        } else if (ch as u32) < 0x20 || ch == '\u{007F}' {
            bad_ctrl += 1;
        }
    }
    if total == 0 || bad_ctrl * 20 > total {
        return None;
    }
    Some(printable_ascii)
}

/// Inspects a file that failed auto-detected opening to determine whether a
/// legacy single-byte encoding (Windows-1252 / ISO-8859-1) or BOM-less UTF-16
/// retry should be offered, while rejecting genuine binary files.
pub fn probe_open_failure(path: &Path) -> Option<OpenEncodingHint> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    const SAMPLE_BYTES: usize = 64 * 1024;
    // Files that would be opened whole are checked whole, as a late byte can fail them.
    let sample_cap = if len > LARGE_FILE_BYTES {
        SAMPLE_BYTES
    } else {
        len as usize
    };
    let mut sample = vec![0u8; sample_cap];
    let mut used = 0;
    while used < sample_cap {
        let n = file.read(&mut sample[used..]).ok()?;
        if n == 0 {
            break;
        }
        used += n;
    }
    sample.truncate(used);
    if sample.is_empty() || detect_bom(&sample).is_some() {
        return None;
    }
    let legacy = !is_utf8_sample(&sample, (sample.len() as u64) < len);
    if !sample.contains(&0) {
        return legacy.then_some(OpenEncodingHint::LegacySingleByte);
    }
    sample.truncate(SAMPLE_BYTES);
    let truncated = (sample.len() as u64) < len;
    if is_single_byte_text(&sample, truncated) {
        // Only paged files can show NULs, so there is nothing to offer for a small one.
        return (legacy && len > LARGE_FILE_BYTES).then_some(OpenEncodingHint::LegacySingleByte);
    }
    if len < 2 || len % 2 != 0 {
        return None;
    }
    let le = score_utf16_candidate(&sample, Encoding::Utf16Le, truncated);
    let be = score_utf16_candidate(&sample, Encoding::Utf16Be, truncated);
    match (le, be) {
        (Some(le_score), Some(be_score)) => Some(OpenEncodingHint::BomlessUtf16 {
            suggested: if be_score > le_score {
                Encoding::Utf16Be
            } else {
                Encoding::Utf16Le
            },
        }),
        (Some(_), None) => Some(OpenEncodingHint::BomlessUtf16 {
            suggested: Encoding::Utf16Le,
        }),
        (None, Some(_)) => Some(OpenEncodingHint::BomlessUtf16 {
            suggested: Encoding::Utf16Be,
        }),
        (None, None) => None,
    }
}

/// Opens `path` while preserving a previously chosen disk encoding when the file
/// has no conflicting on-disk BOM.
pub fn open_with_preferred_encoding(
    path: &Path,
    preferred_encoding: Option<Encoding>,
    cancelled: impl Fn() -> bool,
    mut on_progress: impl FnMut(u64, u64),
) -> io::Result<Opened> {
    let Some(pref) = preferred_encoding else {
        return open_with_encoding(path, None, cancelled, on_progress);
    };
    let mut file = File::open(path)?;
    let mut prefix = [0u8; 3];
    let mut n = 0;
    while n < prefix.len() {
        let read = file.read(&mut prefix[n..])?;
        if read == 0 {
            break;
        }
        n += read;
    }
    drop(file);
    if detect_bom(&prefix[..n]).is_some() {
        return open_with_encoding(path, None, cancelled, on_progress);
    }
    match pref {
        Encoding::Windows1252 | Encoding::Latin1 => {
            open_with_encoding(path, Some(pref), cancelled, on_progress)
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            match open_with_encoding(path, Some(pref), &cancelled, &mut on_progress) {
                Ok(opened) => Ok(opened),
                Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                    open_with_encoding(path, None, cancelled, on_progress)
                }
                Err(err) => Err(err),
            }
        }
        Encoding::Utf8 | Encoding::Utf8Bom => {
            open_with_encoding(path, None, cancelled, on_progress)
        }
    }
}

/// Whether the file on disk begins with `bytes`.
fn starts_with(file: &mut File, bytes: &[u8]) -> io::Result<bool> {
    file.seek(SeekFrom::Start(0))?;
    let mut chunk = [0u8; 64 * 1024];
    for expected in bytes.chunks(chunk.len()) {
        let read = &mut chunk[..expected.len()];
        match file.read_exact(read) {
            Ok(()) if read == expected => {}
            Err(err) if err.kind() != io::ErrorKind::UnexpectedEof => return Err(err),
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// Looks for text added to the file at `path` since `from`. Blocks on the disk.
pub fn follow(path: &Path, from: &FollowFrom) -> io::Result<Followed> {
    const ROOM: u64 = PAGE_BYTES - 16;
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut now = LargeFile {
        file,
        len,
        encoding: from.encoding,
        bom: from.bom,
        format: from.format,
        tail: Vec::new(),
    };
    let seen = from.len - from.tail.len() as u64;
    let restarted = len < from.len || now.read_at(seen, from.tail.len())? != from.tail;
    if restarted {
        if !from.to_end {
            return Ok(Followed::Restarted);
        }
        let prefix = now.read_at(0, 3)?;
        let (encoding, bom) = detect_bom(&prefix).unwrap_or(match from.encoding {
            Encoding::Utf8Bom => (Encoding::Utf8, 0),
            encoding => (encoding, 0),
        });
        now.encoding = encoding;
        now.bom = bom as u64;
        now.format = FileFormat {
            no_bom: bom == 0 && matches!(encoding, Encoding::Utf16Le | Encoding::Utf16Be),
            ..from.format.with_encoding(encoding)
        };
    }
    now.drop_partial_char()?;
    let at_end = from.end >= from.len;
    if !restarted && now.len <= from.len && (at_end || !from.to_end) {
        return Ok(Followed::Unchanged);
    }
    now.remember_tail()?;
    let start = if from.to_end {
        if !restarted && now.len.saturating_sub(from.start) <= ROOM {
            Some(from.start)
        } else if now.len - now.bom <= ROOM {
            Some(now.bom)
        } else {
            // Room for more text, so that the page does not change with every new line.
            Some(now.line_start_after(now.len - PAGE_BYTES / 2)?)
        }
    } else {
        at_end.then_some(from.start)
    };
    let page = start.map(|start| now.page(start)).transpose()?;
    Ok(Followed::Grown {
        file: now,
        page,
        restarted,
    })
}

pub fn open_with_encoding(
    path: &Path,
    forced_encoding: Option<Encoding>,
    cancelled: impl Fn() -> bool,
    on_progress: impl FnMut(u64, u64),
) -> io::Result<Opened> {
    open_as(path, forced_encoding, false, cancelled, on_progress)
}

/// Opens a file of any size in the read-only paged form.
pub fn open_paged(
    path: &Path,
    encoding: Option<Encoding>,
    cancelled: impl Fn() -> bool,
    on_progress: impl FnMut(u64, u64),
) -> io::Result<Opened> {
    open_as(path, encoding, true, cancelled, on_progress)
}

fn open_as(
    path: &Path,
    forced_encoding: Option<Encoding>,
    paged: bool,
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
    let (enc, bom) = match forced_encoding {
        Some(forced) => forced_encoding_and_bom(&prefix[..n], forced),
        None => encoding(&prefix[..n]),
    };
    if paged || stamp.len > LARGE_FILE_BYTES {
        file.seek(SeekFrom::Start(bom as u64))?;
        let mut sample = vec![0; (64 * 1024).min(PAGE_BYTES as usize)];
        let n = file.read(&mut sample)?;
        if cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Open cancelled"));
        }
        sample.truncate(n);
        let mut enc = enc;
        if forced_encoding.is_none() && bom == 0 && enc == Encoding::Utf8 {
            if let Some(declared) = sniff_declared_encoding(&sample) {
                enc = declared;
            }
        }
        // A bounded sample can end inside a multi-byte character.
        let mut decoded = None;
        let mut last_err = None;
        for trim in 0..=4.min(sample.len()) {
            match decode_with_nuls(&sample[..sample.len() - trim], enc) {
                Ok(text) => {
                    decoded = Some(text);
                    break;
                }
                Err(err) => {
                    if last_err.is_none() {
                        last_err = Some(err);
                    }
                }
            }
        }
        let text = match decoded {
            Some(text) => text,
            // The page shows an unpaired surrogate lossily, so it doesn't matter here either.
            None if matches!(enc, Encoding::Utf16Le | Encoding::Utf16Be) => {
                decode_large_slice(&sample[..sample.len() & !1], enc)?.0
            }
            None => return Err(last_err.unwrap_or_else(|| invalid("File is not supported text"))),
        };
        // Pages can show stray NULs, but BOM-less UTF-16 and binaries are not text.
        let utf16 = matches!(enc, Encoding::Utf16Le | Encoding::Utf16Be);
        if text.contains('\0') && (utf16 || !is_single_byte_text(&sample, true)) {
            return Err(invalid("Binary files are not supported"));
        }
        // The sample may have cut a CRLF in half.
        let whole_lines = if bom as u64 + (n as u64) < stamp.len {
            text.strip_suffix('\r').unwrap_or(&text)
        } else {
            &text
        };
        on_progress(stamp.len, stamp.len);
        // A writer may be halfway through a UTF-16 unit.
        let odd = if utf16 {
            (stamp.len - bom as u64) % 2
        } else {
            0
        };
        let mut opened = LargeFile {
            file,
            len: stamp.len - odd,
            encoding: enc,
            bom: bom as u64,
            format: opened_format(whole_lines, enc, bom),
            tail: Vec::new(),
        };
        opened.remember_tail()?;
        return Ok(Opened::Large(opened));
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
    // A log that only grew is opened as it was at first. The tab keeps that stamp, so it counts
    // as changed on disk.
    let changed = bytes.len() as u64 != stamp.len || Stamp::read(path)? != stamp;
    if changed {
        bytes.truncate(stamp.len as usize);
        if bytes.len() as u64 != stamp.len || !starts_with(&mut file, &bytes)? {
            return Err(io::Error::other("File changed while opening it"));
        }
    }
    let mut payload = bytes
        .get(bom..)
        .ok_or_else(|| invalid("Missing text after BOM"))?;
    let mut enc = enc;
    if forced_encoding.is_none() && bom == 0 && enc == Encoding::Utf8 {
        if let Some(declared) = sniff_declared_encoding(payload) {
            enc = declared;
        }
    }
    if changed {
        payload = &payload[..whole_chars(payload, enc)];
    }
    let text = decode(payload, enc)?;
    let format = opened_format(&text, enc, bom);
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
                .map(|c| encode_latin1_char(c).unwrap_or(b'?'))
                .collect();
            tmp.write_all(&bytes)?;
        }
        Encoding::Windows1252 => {
            let bytes: Vec<u8> = contents
                .chars()
                .map(|c| encode_windows1252_char(c).unwrap_or(b'?'))
                .collect();
            tmp.write_all(&bytes)?;
        }
        Encoding::Utf8Bom => {
            tmp.write_all(&[0xef, 0xbb, 0xbf])?;
            tmp.write_all(contents.as_bytes())?;
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            if !format.no_bom {
                tmp.write_all(if format.encoding == Encoding::Utf16Le {
                    &[0xff, 0xfe]
                } else {
                    &[0xfe, 0xff]
                })?;
            }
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
    let mut discard = DeleteOnDrop::new(tmp.path());
    // Carried over before the check below, so nothing slow sits between the check and the rename.
    let old = file_info(path).ok();
    let in_place = match &old {
        Some(old) => old.nNumberOfLinks > 1 || carry_metadata(path, old, &tmp).is_err(),
        None => false,
    };
    let saved = match expected.map(|expected| (expected, Stamp::read(path))) {
        // Deleted since it was opened: recreate it, but never over a newcomer.
        Some((_, Err(err))) if err.kind() == io::ErrorKind::NotFound => {
            tmp.persist_noclobber(path).map_err(|e| {
                if e.error.kind() == io::ErrorKind::AlreadyExists {
                    changed_on_disk()
                } else {
                    e.error
                }
            })?
        }
        Some((expected, disk)) if disk.as_ref().ok() != Some(expected) => {
            return Err(changed_on_disk());
        }
        _ if in_place => return write_in_place(path, tmp.as_file_mut(), expected),
        _ => tmp.persist(path).map_err(|e| e.error)?,
    };
    discard.file = None;
    if let Some(old) = &old {
        // The new text is already in place, so failing here must not fail the save.
        let info = FILE_BASIC_INFO {
            CreationTime: filetime(old.ftCreationTime),
            FileAttributes: FILE_ATTRIBUTE_ARCHIVE
                | old.dwFileAttributes
                    & (FILE_ATTRIBUTE_HIDDEN
                        | FILE_ATTRIBUTE_SYSTEM
                        | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED),
            ..Default::default()
        };
        unsafe {
            SetFileInformationByHandle(
                saved.as_raw_handle(),
                FileBasicInfo,
                (&raw const info).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        };
    }
    Ok(Stamp::from_metadata(&saved.metadata()?))
}

/// Deletes the temporary file of a failed save. Its handle is opened while the file still has
/// its own permissions, as those copied from the original may not allow deleting it.
struct DeleteOnDrop {
    file: Option<File>,
    path: PathBuf,
}

impl DeleteOnDrop {
    fn new(path: &Path) -> Self {
        Self {
            file: File::options().access_mode(DELETE).open(path).ok(),
            path: path.to_owned(),
        }
    }
}

impl Drop for DeleteOnDrop {
    fn drop(&mut self) {
        let Some(file) = &self.file else {
            return;
        };
        // The handle follows a rename. If one took effect but was reported as failed, this file is
        // now the user's document and its temporary name is gone.
        if fs::symlink_metadata(&self.path).is_ok() {
            let info = FILE_DISPOSITION_INFO { DeleteFile: true };
            unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileDispositionInfo,
                    (&raw const info).cast(),
                    size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
            };
        }
    }
}

fn changed_on_disk() -> io::Error {
    io::Error::other("File has changed on disk")
}

fn filetime(time: FILETIME) -> i64 {
    (i64::from(time.dwHighDateTime) << 32) | i64::from(time.dwLowDateTime)
}

fn file_info(path: &Path) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let file = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    match unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(info),
    }
}

/// Copies what a rename over `path` would lose: named streams and permissions. Fails if
/// something exists but cannot be copied, never because the file system has no such thing.
///
/// ReplaceFileW would do this too, but it renames twice, so a crash in between leaves nothing
/// under the original name.
fn carry_metadata(
    path: &Path,
    old: &BY_HANDLE_FILE_INFORMATION,
    tmp: &tempfile::NamedTempFile,
) -> io::Result<()> {
    if old.dwFileAttributes & FILE_ATTRIBUTE_ENCRYPTED != 0
        && file_info(tmp.path())?.dwFileAttributes & FILE_ATTRIBUTE_ENCRYPTED == 0
    {
        return Err(io::ErrorKind::Unsupported.into());
    }
    for name in named_streams(path)? {
        let on = |base: &Path| {
            let mut stream = base.as_os_str().to_owned();
            stream.push(&name);
            PathBuf::from(stream)
        };
        let mut copy = File::create(on(tmp.path()))?;
        io::copy(&mut File::open(on(path))?, &mut copy)?;
        copy.sync_all()?;
    }
    if let Some(mut dacl) = read_dacl(path)? {
        if read_dacl(tmp.path())?.as_ref() != Some(&dacl) {
            write_dacl(tmp.path(), &mut dacl)?;
        }
    }
    Ok(())
}

fn is_unsupported(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error().map(|code| code as u32),
        Some(
            ERROR_INVALID_FUNCTION
                | ERROR_NOT_SUPPORTED
                | ERROR_INVALID_PARAMETER
                | ERROR_CALL_NOT_IMPLEMENTED
        )
    )
}

/// The alternate data streams of `path`, as `:name:$DATA`.
fn named_streams(path: &Path) -> io::Result<Vec<OsString>> {
    let mut data = WIN32_FIND_STREAM_DATA::default();
    let find = unsafe {
        FindFirstStreamW(
            wide(path).as_ptr(),
            FindStreamInfoStandard,
            (&raw mut data).cast(),
            0,
        )
    };
    let mut names = Vec::new();
    let mut more = find != INVALID_HANDLE_VALUE;
    while more {
        let len = data.cStreamName.iter().position(|&unit| unit == 0);
        let name = OsString::from_wide(&data.cStreamName[..len.unwrap_or(data.cStreamName.len())]);
        if name != "::$DATA" {
            names.push(name);
        }
        more = unsafe { FindNextStreamW(find, (&raw mut data).cast()) } != 0;
    }
    let err = io::Error::last_os_error();
    if find != INVALID_HANDLE_VALUE {
        unsafe { FindClose(find) };
    }
    if err.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) || is_unsupported(&err) {
        Ok(names)
    } else {
        Err(err)
    }
}

/// A security descriptor holding only the permissions of `path`, or `None` where the file
/// system has none.
fn read_dacl(path: &Path) -> io::Result<Option<Vec<u64>>> {
    let name = wide(path);
    let mut dacl: Vec<u64> = Vec::new();
    loop {
        let mut needed = 0;
        let size = (dacl.len() * size_of::<u64>()) as u32;
        if unsafe {
            GetFileSecurityW(
                name.as_ptr(),
                DACL_SECURITY_INFORMATION,
                dacl.as_mut_ptr().cast(),
                size,
                &mut needed,
            )
        } != 0
        {
            return Ok(Some(dacl));
        }
        let err = io::Error::last_os_error();
        if needed > size {
            dacl = vec![0; (needed as usize).div_ceil(size_of::<u64>())];
        } else if is_unsupported(&err) {
            return Ok(None);
        } else {
            return Err(err);
        }
    }
}

fn write_dacl(path: &Path, dacl: &mut [u64]) -> io::Result<()> {
    let descriptor = dacl.as_mut_ptr().cast();
    let (mut control, mut revision) = (0, 0);
    unsafe {
        GetSecurityDescriptorControl(descriptor, &mut control, &mut revision);
        if control & SE_DACL_AUTO_INHERITED != 0 {
            // Without this request the file would stop following its folder's permissions.
            SetSecurityDescriptorControl(
                descriptor,
                SE_DACL_AUTO_INHERIT_REQ,
                SE_DACL_AUTO_INHERIT_REQ,
            );
        }
        if SetFileSecurityW(wide(path).as_ptr(), DACL_SECURITY_INFORMATION, descriptor) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Rewrites `path` itself, for files a rename would detach from their other hard links or
/// strip of metadata. A crash can leave the file half written, so until it is complete both
/// the new text (the caller's temporary file) and the old (a `.bak`) stay on disk beside it.
fn write_in_place(
    path: &Path,
    new: &mut (impl Read + Seek),
    expected: Option<&Stamp>,
) -> io::Result<Stamp> {
    let mut file = File::options()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)?;
    let old = Stamp::from_metadata(&file.metadata()?);
    if expected.is_some_and(|expected| *expected != old) {
        return Err(changed_on_disk());
    }
    let mut prefix = path.file_name().unwrap_or_default().to_owned();
    prefix.push(".");
    let mut backup = tempfile::Builder::new()
        .prefix(&prefix)
        .suffix(".bak")
        .tempfile_in(path.parent().unwrap_or(Path::new("")))?;
    io::copy(&mut file, &mut backup)?;
    backup.as_file().sync_all()?;
    let len = new.seek(SeekFrom::End(0))?;
    let mut overwrite = |source: &mut dyn ReadSeek, len: u64, old_len: u64| {
        if len > old_len {
            // Claims the space first, so a full disk is noticed before any text is lost.
            file.set_len(len)?;
        }
        source.rewind()?;
        file.rewind()?;
        io::copy(source, &mut file)?;
        file.set_len(len)?;
        file.sync_all()
    };
    if let Err(err) = overwrite(new, len, old.len) {
        if overwrite(backup.as_file_mut(), old.len, old.len).is_err() {
            // The only copy of the old text, so it stays even if `keep` fails.
            backup.disable_cleanup(true);
            let kept = backup.path().to_owned();
            let _ = backup.keep();
            return Err(io::Error::other(format!(
                "{err}\n\nThe previous contents are in {}",
                kept.display()
            )));
        } else if let Some(modified) = old.modified {
            // The text is what it was, so the tab must not see a changed file.
            let _ = file.set_modified(modified);
        }
        return Err(err);
    }
    Ok(Stamp::from_metadata(&file.metadata()?))
}

trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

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
    /// A starting point for `follow`, for a view that shows `start..end`. With `to_end` the view
    /// moves to the end of the file, and otherwise stays where it is.
    pub fn follow_from(&self, start: u64, end: u64, to_end: bool) -> FollowFrom {
        FollowFrom {
            len: self.len,
            encoding: self.encoding,
            bom: self.bom,
            format: self.format,
            tail: self.tail.clone(),
            start,
            end,
            to_end,
        }
    }
    fn remember_tail(&mut self) -> io::Result<()> {
        let count = self.len.min(256);
        self.tail = self.read_at(self.len - count, count as usize)?;
        Ok(())
    }
    /// Leaves out a character that is not written completely yet.
    fn drop_partial_char(&mut self) -> io::Result<()> {
        let text = self.len.saturating_sub(self.bom);
        // The parity of the count keeps UTF-16 units aligned.
        let count = text.min(4 + text % 2);
        let end = self.read_at(self.len - count, count as usize)?;
        let whole = whole_chars(&end, self.encoding) as u64;
        self.len = self.len - count + whole;
        Ok(())
    }
    /// The start of the first line after `from`, or `from` if there is none close by.
    fn line_start_after(&mut self, from: u64) -> io::Result<u64> {
        let utf16 = matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be);
        let from = from - if utf16 { (from - self.bom) % 2 } else { 0 };
        let count = (self.len - from).min(PAGE_BYTES / 4) as usize;
        let data = self.read_at(from, count)?;
        let line_end = if utf16 {
            data.chunks_exact(2)
                .position(|unit| utf16_word(unit, self.encoding) == b'\n' as u16)
                .map(|at| at * 2 + 2)
        } else {
            memchr::memchr(b'\n', &data).map(|at| at + 1)
        };
        Ok(from + line_end.unwrap_or(0) as u64)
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
        let utf8 = matches!(self.encoding, Encoding::Utf8 | Encoding::Utf8Bom);
        if utf16 {
            start -= (start - self.bom) % 2;
        }
        // Include a few surrounding bytes to align both ends with character and CRLF boundaries.
        let before = start.saturating_sub(4).max(self.bom);
        let data = self.read_at(before, ((self.len - before).min(PAGE_BYTES + 8)) as usize)?;
        let mut offset = (start - before) as usize;
        if offset > data.len() || (start < self.len && offset == data.len()) {
            return Err(io::Error::other("File was truncated. Reload it from disk."));
        }
        if utf16 {
            if offset >= 2
                && offset + 1 < data.len()
                && (0xdc00..=0xdfff).contains(&utf16_word(&data[offset..offset + 2], self.encoding))
            {
                offset -= 2;
            }
            if offset >= 2
                && offset + 1 < data.len()
                && utf16_word(&data[offset..offset + 2], self.encoding) == 10
                && utf16_word(&data[offset - 2..offset], self.encoding) == 13
            {
                offset -= 2;
            }
        } else {
            if utf8 {
                while offset > 0 && offset < data.len() && data[offset] & 0xc0 == 0x80 {
                    offset -= 1;
                }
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
            if end < data.len()
                && end > offset + 2
                && (0xd800..=0xdbff).contains(&utf16_word(&data[end - 2..end], self.encoding))
            {
                end -= 2;
            }
            if end + 1 < data.len()
                && end > offset + 2
                && utf16_word(&data[end - 2..end], self.encoding) == 13
                && utf16_word(&data[end..end + 2], self.encoding) == 10
            {
                end -= 2;
            }
        } else {
            if utf8 && end < data.len() {
                let mut probe = end;
                let mut back = 0usize;
                while back < 3 && probe > offset && (data[probe] & 0xc0) == 0x80 {
                    probe -= 1;
                    back += 1;
                }
                if probe < end && probe > offset {
                    let lead = data[probe];
                    let expected = if lead & 0xe0 == 0xc0 {
                        2
                    } else if lead & 0xf0 == 0xe0 {
                        3
                    } else if lead & 0xf8 == 0xf0 {
                        4
                    } else {
                        0
                    };
                    if expected > 0 && (end - probe) < expected {
                        end = probe;
                    }
                }
            }
            if end < data.len() && end > offset + 1 && data[end - 1] == b'\r' && data[end] == b'\n'
            {
                end -= 1;
            }
        }
        if start < self.len && end <= offset {
            return Err(io::Error::other("File was truncated. Reload it from disk."));
        }
        let (decoded_text, had_invalid_utf8) =
            decode_large_slice(&data[offset..end], self.encoding)?;
        let mut text = normalize(decoded_text);
        if text.contains('\0') {
            // RichEdit cannot hold a NUL. Pages are read-only, so this never reaches the file.
            text = text.replace('\0', "\u{FFFD}");
        }
        Ok(Page {
            start,
            end: before + end as u64,
            text,
            had_invalid_utf8,
        })
    }

    /// Maps a raw file byte range `[raw_start, raw_start + raw_len)` within `page`
    /// to exact normalized UTF-16 `(start, end)` indices in `page.text`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn map_raw_range_to_utf16(
        &mut self,
        page: &Page,
        raw_start: u64,
        raw_len: usize,
    ) -> io::Result<Option<(i32, i32)>> {
        if page.end < page.start || page.end - page.start > PAGE_BYTES {
            return Err(invalid("Page range exceeds PAGE_BYTES"));
        }
        let raw_end = raw_start.saturating_add(raw_len as u64);
        if raw_start < page.start || raw_end > page.end {
            return Ok(None);
        }
        let page_len = (page.end - page.start) as usize;
        if page_len == 0 {
            return Ok(Some((0, 0)));
        }
        let raw = self.read_at(page.start, page_len)?;
        if raw.len() < page_len {
            return Err(io::Error::other("File was truncated. Reload it from disk."));
        }
        let target_start = (raw_start - page.start) as usize;
        let target_end = (raw_end - page.start) as usize;

        let mut ri = 0usize;
        let mut utf16_pos = 0usize;
        let mut out_start = (target_start == 0).then_some(0usize);
        let mut out_end = (target_end == 0).then_some(0usize);

        while let Some((step_raw, _, step_u16)) = next_norm_step(&raw, ri, self.encoding) {
            let next_ri = ri + step_raw;
            let next_u16 = utf16_pos + step_u16;
            if out_start.is_none() && target_start < next_ri {
                out_start = Some(utf16_pos);
            }
            if out_end.is_none() && target_end <= next_ri {
                out_end = Some(if target_end <= ri {
                    utf16_pos
                } else {
                    next_u16
                });
            }
            ri = next_ri;
            utf16_pos = next_u16;
            if out_start.is_some() && out_end.is_some() {
                break;
            }
        }

        let s = out_start.unwrap_or(utf16_pos);
        let e = out_end.unwrap_or(utf16_pos);
        let s_i32 = i32::try_from(s).map_err(|_| invalid("UTF-16 offset overflow"))?;
        let e_i32 = i32::try_from(e).map_err(|_| invalid("UTF-16 offset overflow"))?;
        Ok(Some((s_i32, e_i32)))
    }

    fn encode_single_pattern(&self, text: &str, match_case: bool) -> Option<Vec<u8>> {
        let needle_cow: std::borrow::Cow<'_, str> = if match_case {
            std::borrow::Cow::Borrowed(text)
        } else {
            std::borrow::Cow::Owned(text.to_ascii_lowercase())
        };
        match self.encoding {
            Encoding::Utf8 | Encoding::Utf8Bom => Some(needle_cow.as_bytes().to_vec()),
            Encoding::Latin1 => needle_cow
                .chars()
                .map(encode_latin1_char)
                .collect::<Option<Vec<u8>>>(),
            Encoding::Windows1252 => needle_cow
                .chars()
                .map(encode_windows1252_char)
                .collect::<Option<Vec<u8>>>(),
            Encoding::Utf16Le => Some(
                needle_cow
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect(),
            ),
            Encoding::Utf16Be => Some(
                needle_cow
                    .encode_utf16()
                    .flat_map(u16::to_be_bytes)
                    .collect(),
            ),
        }
    }

    fn encode_patterns(&self, needle: &str, match_case: bool) -> Vec<Vec<u8>> {
        let normalized = crate::search::normalize_newlines(needle);
        if !normalized.contains('\n') {
            return match self.encode_single_pattern(&normalized, match_case) {
                Some(p) if !p.is_empty() => vec![p],
                _ => Vec::new(),
            };
        }
        let mut variants = Vec::with_capacity(3);
        let Some(lf) = self.encode_single_pattern(&normalized, match_case) else {
            return Vec::new();
        };
        let Some(crlf) = self.encode_single_pattern(&normalized.replace('\n', "\r\n"), match_case)
        else {
            return Vec::new();
        };
        if !crlf.is_empty() {
            variants.push(crlf);
        }
        if !lf.is_empty() {
            variants.push(lf);
        }
        if self.format.eol == Eol::Cr || self.format.mixed_eol {
            if let Some(cr) =
                self.encode_single_pattern(&normalized.replace('\n', "\r"), match_case)
            {
                if !cr.is_empty() {
                    variants.push(cr);
                }
            }
        }
        variants
    }

    /// Whether a match ending where `buffer` does may stop between CR and LF. The next chunk
    /// finds it again, whole.
    fn may_split_crlf(&self, buffer: &[u8], match_end: usize, buffer_end: u64) -> bool {
        match_end == buffer.len()
            && buffer_end < self.len
            && buffer.ends_with(match self.encoding {
                Encoding::Utf16Le => b"\r\0",
                Encoding::Utf16Be => b"\0\r",
                _ => b"\r",
            })
    }

    fn lower_search_buf(&self, src: &[u8], dst: &mut Vec<u8>) {
        dst.clear();
        dst.extend_from_slice(src);
        match self.encoding {
            Encoding::Utf8 | Encoding::Utf8Bom | Encoding::Latin1 | Encoding::Windows1252 => {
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
        snippet_from_buffer_with_encoding(buffer, self.encoding, at, pat_len)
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
                whole_word: false,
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
        if options.whole_word {
            let escaped = regex::escape(&crate::search::normalize_newlines(needle));
            let regex_opts = crate::search::SearchOptions {
                regex: true,
                ..options
            };
            return self.find_regex_with_progress(
                &escaped,
                start,
                regex_opts,
                cancelled,
                on_progress,
            );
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
        // An odd carry would misalign the code units of every later chunk.
        let carry_len = max_pat_len.saturating_sub(if utf16 { 2 } else { 1 });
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
            let mut earliest = EarliestMatch::new(&finders, haystack);
            while let Some((found, pat_len)) = earliest.find(cursor) {
                let candidate = base + found as u64;
                if (!utf16 || (candidate - self.bom) % 2 == 0)
                    && !self.may_split_crlf(&buffer, found + pat_len, pos + read as u64)
                {
                    return Ok(Some((candidate, pat_len)));
                }
                cursor = found + 1;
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
        if options.whole_word {
            let escaped = regex::escape(&crate::search::normalize_newlines(needle));
            let regex_opts = crate::search::SearchOptions {
                regex: true,
                ..options
            };
            return self.find_all_regex_with_progress(
                &escaped,
                regex_opts,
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
        // An odd carry would misalign the code units of every later chunk.
        let carry_len = max_pat_len.saturating_sub(if utf16 { 2 } else { 1 });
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
            let mut earliest = EarliestMatch::new(&finders, haystack);
            while let Some((rel, pat_len)) = earliest.find(cursor) {
                let candidate = base + rel as u64;
                if (!utf16 || (candidate - self.bom) % 2 == 0)
                    && candidate >= last_match_end
                    && !self.may_split_crlf(&buffer, rel + pat_len, pos + read as u64)
                {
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
            Encoding::Latin1 | Encoding::Windows1252 => {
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
                    let word = utf16_word(&data[start..start + 2], self.encoding);
                    if (0xdc00..=0xdfff).contains(&word) {
                        start = (start + 2).min(data.len());
                    }
                }
                if start >= 2
                    && start + 1 < data.len()
                    && utf16_word(&data[start - 2..start], self.encoding) == 13
                    && utf16_word(&data[start..start + 2], self.encoding) == 10
                {
                    start = (start + 2).min(data.len());
                }
            }
            Encoding::Utf8 | Encoding::Utf8Bom => {
                while start < data.len() && (data[start] & 0xc0) == 0x80 {
                    start += 1;
                }
                if start > 0
                    && start < data.len()
                    && data[start - 1] == b'\r'
                    && data[start] == b'\n'
                {
                    start += 1;
                }
            }
            Encoding::Latin1 | Encoding::Windows1252 => {
                if start > 0
                    && start < data.len()
                    && data[start - 1] == b'\r'
                    && data[start] == b'\n'
                {
                    start += 1;
                }
            }
        }
        start
    }

    fn scan_regex_chunks(
        &mut self,
        pattern: &str,
        start: u64,
        options: crate::search::SearchOptions,
        cancelled: impl Fn() -> bool,
        mut on_event: impl FnMut(RegexScanEvent<'_>) -> bool,
    ) -> io::Result<()> {
        let compiled = crate::search::CompiledQuery::compile(pattern, options)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        let re = match &compiled {
            crate::search::CompiledQuery::Regex(re) => re,
            _ => unreachable!("regex compilation always yields Regex"),
        };
        let utf16 = matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be);
        let mut pos = start.max(self.bom).min(self.len);
        if utf16 && (pos - self.bom) % 2 != 0 {
            pos += 1;
        }
        // Where the search goes on. A chunk starts with text that was searched before, and starting
        // over inside an earlier match would pair up later ones wrongly.
        let mut resume = pos;
        let chunk_bytes: u64 = 1024 * 1024;
        let carry_bytes: usize = 64 * 1024;
        let lookahead_bytes: usize = 4 * 1024;
        let mut buffer = Vec::with_capacity(chunk_bytes as usize + carry_bytes);

        // Seed real-file lookbehind context when starting past BOM so \A, ^, and \b see true context.
        if pos > self.bom {
            let mut read_from = pos.saturating_sub(16).max(self.bom);
            if utf16 {
                read_from -= (read_from - self.bom) % 2;
            }
            let pre_len = (pos - read_from) as usize;
            buffer = self.read_at(read_from, pre_len)?;
            let actual_pos = read_from + buffer.len() as u64;
            if read_from > self.bom && !buffer.is_empty() {
                let mut skip = self.align_carry_start(&buffer, 0);
                if utf16 {
                    if skip + 1 < buffer.len()
                        && utf16_word(&buffer[skip..skip + 2], self.encoding) == 10
                    {
                        skip = (skip + 2).min(buffer.len());
                    }
                } else if skip < buffer.len() && buffer[skip] == b'\n' {
                    skip += 1;
                }
                buffer.drain(..skip.min(buffer.len()));
            }
            buffer.reserve(chunk_bytes as usize + carry_bytes);
            pos = actual_pos;
        }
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
            let has_lookbehind = base > self.bom;
            let has_lookahead = !at_eof;
            let max_raw_start = if has_lookahead {
                valid_len.saturating_sub(lookahead_bytes)
            } else {
                valid_len
            };

            let (norm_cow, identity) = decode_chunk_for_regex(slice, self.encoding)?;
            let mut mapper = NormToRawMapper::new(slice, self.encoding, identity);
            let min_raw_start = resume.saturating_sub(base) as usize;
            let mut scan_pos = if min_raw_start > 0 {
                mapper.advance_to_raw(min_raw_start)
            } else {
                0
            };
            if has_lookbehind {
                let first_char_len = norm_cow.chars().next().map_or(0, char::len_utf8);
                scan_pos = scan_pos.max(first_char_len);
            }

            while scan_pos <= norm_cow.len() {
                if cancelled() {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Search cancelled",
                    ));
                }
                let Some(m) = re.find_at(&norm_cow, scan_pos) else {
                    break;
                };
                let raw_start = mapper.advance_to_norm(m.start());
                let raw_end = mapper.advance_to_norm(m.end());
                if has_lookahead && (raw_start >= max_raw_start || m.end() == norm_cow.len()) {
                    break;
                }
                let candidate = base + raw_start as u64;
                if candidate >= resume
                    && !on_event(RegexScanEvent::Match {
                        candidate,
                        raw_start,
                        raw_len: raw_end.saturating_sub(raw_start),
                        slice,
                    })
                {
                    return Ok(());
                }
                if m.end() > m.start() {
                    scan_pos = m.end();
                } else if m.end() < norm_cow.len() {
                    let next = norm_cow[m.end()..].chars().next().map_or(1, char::len_utf8);
                    scan_pos = m.end() + next;
                } else {
                    break;
                }
                resume = resume.max(base + mapper.advance_to_norm(scan_pos) as u64);
            }

            pos = next_pos;
            if !on_event(RegexScanEvent::Progress(pos)) {
                return Ok(());
            }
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
        Ok(())
    }

    fn find_regex_with_progress(
        &mut self,
        pattern: &str,
        start: u64,
        options: crate::search::SearchOptions,
        cancelled: impl Fn() -> bool,
        mut on_progress: impl FnMut(u64, u64),
    ) -> io::Result<Option<(u64, usize)>> {
        let total_len = self.len;
        let mut found = None;
        self.scan_regex_chunks(pattern, start, options, cancelled, |event| match event {
            RegexScanEvent::Match {
                candidate, raw_len, ..
            } => {
                found = Some((candidate, raw_len.max(1)));
                false
            }
            RegexScanEvent::Progress(pos) => {
                on_progress(pos, total_len);
                true
            }
        })?;
        Ok(found)
    }

    fn find_all_regex_with_progress(
        &mut self,
        pattern: &str,
        options: crate::search::SearchOptions,
        max_results: usize,
        cancelled: impl Fn() -> bool,
        mut on_progress: impl FnMut(u64, usize),
    ) -> io::Result<LargeSearchAll> {
        let mut matches = Vec::new();
        let mut total = 0usize;
        let mut last_match_end: u64 = 0;
        let encoding = self.encoding;
        let bom = self.bom.min(self.len);
        self.scan_regex_chunks(pattern, bom, options, cancelled, |event| match event {
            RegexScanEvent::Match {
                candidate,
                raw_start,
                raw_len,
                slice,
            } => {
                if candidate >= last_match_end {
                    total += 1;
                    last_match_end = candidate + raw_len.max(1) as u64;
                    if matches.len() < max_results {
                        let snippet = snippet_from_buffer_with_encoding(
                            slice,
                            encoding,
                            raw_start,
                            raw_len.min(120),
                        );
                        matches.push(LargeMatch {
                            offset: candidate,
                            snippet,
                        });
                    }
                }
                true
            }
            RegexScanEvent::Progress(pos) => {
                on_progress(pos, total);
                true
            }
        })?;

        Ok(LargeSearchAll {
            truncated: total > matches.len(),
            matches,
            total,
        })
    }
}

enum RegexScanEvent<'a> {
    Match {
        candidate: u64,
        raw_start: usize,
        raw_len: usize,
        slice: &'a [u8],
    },
    Progress(u64),
}

fn snippet_from_buffer_with_encoding(
    buffer: &[u8],
    enc: Encoding,
    at: usize,
    pat_len: usize,
) -> String {
    let utf16 = matches!(enc, Encoding::Utf16Le | Encoding::Utf16Be);
    let pad = if utf16 { 96 } else { 48 };
    let mut s = at.saturating_sub(pad);
    let mut e = (at + pat_len + pad).min(buffer.len());
    if utf16 {
        s -= s % 2;
        e -= (e - s) % 2;
    } else if matches!(enc, Encoding::Utf8 | Encoding::Utf8Bom) {
        while s < at && (buffer[s] & 0xc0) == 0x80 {
            s += 1;
        }
        while e > at + pat_len && e < buffer.len() && (buffer[e] & 0xc0) == 0x80 {
            e -= 1;
        }
    }
    let raw = decode_large_slice(&buffer[s..e], enc)
        .map(|(text, _)| text)
        .unwrap_or_default();
    raw.chars()
        .map(|c| match c {
            '\r' | '\n' | '\t' => ' ',
            '\0' => '\u{FFFD}',
            _ => c,
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

fn utf16_word(slice: &[u8], enc: Encoding) -> u16 {
    if enc == Encoding::Utf16Le {
        u16::from_le_bytes([slice[0], slice[1]])
    } else {
        u16::from_be_bytes([slice[0], slice[1]])
    }
}

/// Returns `(step_raw_bytes, step_norm_utf8_bytes, step_norm_utf16_units)` at `raw[ri..]`.
fn next_norm_step(raw: &[u8], ri: usize, enc: Encoding) -> Option<(usize, usize, usize)> {
    match enc {
        Encoding::Utf8 | Encoding::Utf8Bom => {
            if ri >= raw.len() {
                return None;
            }
            // One character is at most 4 bytes; validating more makes a full walk quadratic.
            let head = &raw[ri..raw.len().min(ri + 4)];
            let (ch, ch_raw_len) = match std::str::from_utf8(head) {
                Ok(valid) => {
                    let ch = valid.chars().next().unwrap();
                    (ch, ch.len_utf8())
                }
                Err(err) => {
                    let ok = err.valid_up_to();
                    if ok > 0 {
                        let ch = std::str::from_utf8(&head[..ok])
                            .unwrap()
                            .chars()
                            .next()
                            .unwrap();
                        (ch, ch.len_utf8())
                    } else {
                        let bad_len = err.error_len().unwrap_or(head.len());
                        ('\u{FFFD}', bad_len)
                    }
                }
            };
            if ch == '\r' {
                let step = 1 + usize::from(raw.get(ri + 1) == Some(&b'\n'));
                Some((step, 1, 1))
            } else {
                Some((ch_raw_len, ch.len_utf8(), ch.len_utf16()))
            }
        }
        Encoding::Latin1 => {
            if ri >= raw.len() {
                return None;
            }
            let b = raw[ri];
            if b == b'\r' {
                Some((1 + usize::from(raw.get(ri + 1) == Some(&b'\n')), 1, 1))
            } else {
                let ch = b as char;
                Some((1, ch.len_utf8(), ch.len_utf16()))
            }
        }
        Encoding::Windows1252 => {
            if ri >= raw.len() {
                return None;
            }
            let b = raw[ri];
            if b == b'\r' {
                Some((1 + usize::from(raw.get(ri + 1) == Some(&b'\n')), 1, 1))
            } else {
                let ch = decode_windows1252_byte(b);
                Some((1, ch.len_utf8(), ch.len_utf16()))
            }
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            if ri + 1 >= raw.len() {
                return None;
            }
            let w0 = utf16_word(&raw[ri..ri + 2], enc);
            if w0 == 13 {
                let is_crlf = ri + 3 < raw.len() && utf16_word(&raw[ri + 2..ri + 4], enc) == 10;
                Some((if is_crlf { 4 } else { 2 }, 1, 1))
            } else if (0xd800..=0xdbff).contains(&w0) && ri + 3 < raw.len() {
                let w1 = utf16_word(&raw[ri + 2..ri + 4], enc);
                if (0xdc00..=0xdfff).contains(&w1) {
                    Some((4, 4, 2))
                } else {
                    Some((2, 3, 1))
                }
            } else {
                let ch = char::from_u32(u32::from(w0)).unwrap_or('\u{FFFD}');
                Some((2, ch.len_utf8(), ch.len_utf16()))
            }
        }
    }
}

struct NormToRawMapper<'a> {
    raw: &'a [u8],
    enc: Encoding,
    identity: bool,
    ri: usize,
    ni: usize,
}

impl<'a> NormToRawMapper<'a> {
    fn new(raw: &'a [u8], enc: Encoding, identity: bool) -> Self {
        Self {
            raw,
            enc,
            identity,
            ri: 0,
            ni: 0,
        }
    }

    fn advance_to_norm(&mut self, target_ni: usize) -> usize {
        if self.identity {
            return target_ni.min(self.raw.len());
        }
        while self.ni < target_ni {
            let Some((step_raw, step_norm_utf8, _)) = next_norm_step(self.raw, self.ri, self.enc)
            else {
                return self.raw.len();
            };
            self.ri += step_raw;
            self.ni += step_norm_utf8;
        }
        self.ri
    }

    fn advance_to_raw(&mut self, target_ri: usize) -> usize {
        if self.identity {
            if let Ok(s) = std::str::from_utf8(self.raw) {
                let mut pos = target_ri.min(s.len());
                while pos < s.len() && !s.is_char_boundary(pos) {
                    pos += 1;
                }
                self.ri = pos;
                self.ni = pos;
                return pos;
            }
        }
        while self.ri < target_ri {
            let Some((step_raw, step_norm_utf8, _)) = next_norm_step(self.raw, self.ri, self.enc)
            else {
                break;
            };
            self.ri += step_raw;
            self.ni += step_norm_utf8;
        }
        self.ni
    }
}

/// Finds the earliest match of several patterns in one chunk. It remembers where each pattern
/// comes next, so one that is rare or absent is not searched for again after every match.
struct EarliestMatch<'a> {
    finders: &'a [(memchr::memmem::Finder<'a>, usize)],
    haystack: &'a [u8],
    next: Vec<Option<usize>>,
}

impl<'a> EarliestMatch<'a> {
    fn new(finders: &'a [(memchr::memmem::Finder<'a>, usize)], haystack: &'a [u8]) -> Self {
        let next = finders.iter().map(|(f, _)| f.find(haystack)).collect();
        Self {
            finders,
            haystack,
            next,
        }
    }

    /// The first match at or after `from`, which must not go back, and its length.
    fn find(&mut self, from: usize) -> Option<(usize, usize)> {
        let mut best: Option<(usize, usize)> = None;
        for ((finder, pat_len), next) in self.finders.iter().zip(&mut self.next) {
            if next.is_some_and(|at| at < from) {
                *next = finder.find(&self.haystack[from..]).map(|at| from + at);
            }
            if let Some(at) = *next {
                if best.is_none_or(|(best_at, _)| at < best_at) {
                    best = Some((at, *pat_len));
                }
            }
        }
        best
    }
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
    let (decoded, _) = decode_large_slice(raw, enc)?;
    let decoded = normalize(decoded);
    Ok((std::borrow::Cow::Owned(decoded), false))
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
    fn bl058_save_keeps_streams_attributes_creation_time_and_permissions() {
        use std::os::windows::fs::{FileTimesExt, MetadataExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt");
        fs::write(&path, "old").unwrap();
        let stream = |name: &str| PathBuf::from(format!("{}:{name}", path.display()));
        fs::write(stream("Zone.Identifier"), "[ZoneTransfer]\r\nZoneId=3").unwrap();
        fs::write(stream("big"), vec![7; 200_000]).unwrap();
        let created = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_created(created))
            .unwrap();
        let run = |program: &str, args: &[&str]| {
            let ok = std::process::Command::new(program)
                .args(args)
                .arg(&path)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "{program}");
        };
        run("attrib", &["+h", "+s"]);

        // First with inherited permissions plus one of its own, then cut off from the folder.
        for extra in [["/deny", "*S-1-5-32-546:(W)"], ["/inheritance:d", "/q"]] {
            let status = std::process::Command::new("icacls")
                .arg(&path)
                .args(extra)
                .output()
                .unwrap()
                .status;
            assert!(status.success());
            let before = read_dacl(&path).unwrap().unwrap();
            let stamp = Stamp::read(&path).unwrap();
            let saved = save(&path, "new text", FileFormat::default(), Some(&stamp)).unwrap();

            assert_eq!(fs::read(&path).unwrap(), b"new text");
            assert_eq!(saved, Stamp::read(&path).unwrap());
            assert_eq!(
                fs::read(stream("Zone.Identifier")).unwrap(),
                b"[ZoneTransfer]\r\nZoneId=3"
            );
            assert_eq!(fs::read(stream("big")).unwrap(), vec![7; 200_000]);
            let metadata = fs::metadata(&path).unwrap();
            assert_eq!(metadata.created().unwrap(), created);
            assert_eq!(metadata.file_attributes() & 0x6, 0x6, "hidden and system");
            assert_eq!(read_dacl(&path).unwrap().unwrap(), before);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn bl058_save_writes_through_hard_links() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt");
        let link = dir.path().join("link.txt");
        fs::write(&path, "old").unwrap();
        fs::hard_link(&path, &link).unwrap();
        for text in ["longer than before", "short"] {
            let stamp = Stamp::read(&path).unwrap();
            let saved = save(&path, text, FileFormat::default(), Some(&stamp)).unwrap();
            assert_eq!(fs::read_to_string(&link).unwrap(), text);
            assert_eq!(saved, Stamp::read(&path).unwrap());
        }
        // The accepted disk state still decides, and nothing is left behind.
        let stale = Stamp::read(&path).unwrap();
        fs::write(&link, "changed elsewhere").unwrap();
        assert!(save(&path, "ours", FileFormat::default(), Some(&stale)).is_err());
        assert!(write_in_place(&path, &mut io::Cursor::new(b"ours"), Some(&stale)).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "changed elsewhere");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn bl058_failed_in_place_write_restores_the_old_text() {
        struct Failing(u64);
        impl Read for Failing {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0 >= 100_000 {
                    return Err(io::Error::other("disk error"));
                }
                self.0 += buf.len() as u64;
                buf.fill(b'n');
                Ok(buf.len())
            }
        }
        impl Seek for Failing {
            fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
                Ok(300_000)
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt");
        let old: Vec<u8> = (0..200_000u32).map(|i| b'a' + (i % 26) as u8).collect();
        fs::write(&path, &old).unwrap();
        let stamp = Stamp::read(&path).unwrap();
        let err = write_in_place(&path, &mut Failing(0), Some(&stamp)).unwrap_err();
        assert_eq!(Stamp::read(&path).unwrap(), stamp);
        assert_eq!(err.to_string(), "disk error");
        assert_eq!(fs::read(&path).unwrap(), old);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn bl058_failed_save_leaves_the_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt");
        fs::write(&path, "old").unwrap();
        let stamp = Stamp::read(&path).unwrap();
        for hard_linked in [false, true] {
            if hard_linked {
                fs::hard_link(&path, dir.path().join("link.txt")).unwrap();
            }
            let files = fs::read_dir(dir.path()).unwrap().count();
            let reader = File::options()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(&path)
                .unwrap();
            assert!(save(&path, "new", FileFormat::default(), Some(&stamp)).is_err());
            drop(reader);
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            permissions.set_readonly(true);
            fs::set_permissions(&path, permissions.clone()).unwrap();
            assert!(save(&path, "new", FileFormat::default(), Some(&stamp)).is_err());
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            fs::set_permissions(&path, permissions).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "old");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), files);
        }
    }
    #[test]
    fn bl078_only_characters_richedit_changes_are_detected() {
        let altered =
            |c: u32| matches!(c, 0x07 | 0x2028 | 0x2029 | 0xfdd0..=0xfdef | 0xfff9..=0xffff);
        for c in (0..0x1_1000).filter_map(char::from_u32) {
            assert_eq!(
                is_altered_on_load(&format!("a{c}b")),
                altered(c as u32),
                "{:x}",
                c as u32
            );
        }
    }

    #[test]
    fn bl060_mixed_line_endings_are_detected_and_the_most_common_wins() {
        for (text, expected) in [
            ("", (Eol::Lf, false)),
            ("a", (Eol::Lf, false)),
            ("a\nb\n", (Eol::Lf, false)),
            ("a\r\nb\r\n", (Eol::CrLf, false)),
            ("a\rb\r", (Eol::Cr, false)),
            ("a\nb\r\nc\r\n", (Eol::CrLf, true)),
            ("a\r\nb\nc\n", (Eol::Lf, true)),
            ("a\r\nb\nc", (Eol::CrLf, true)),
            ("a\nb\r\nc\r", (Eol::Lf, true)),
            ("a\n\r", (Eol::Lf, true)),
            ("a\r\r\nb\r\n", (Eol::CrLf, true)),
        ] {
            assert_eq!(detect_eol(text), expected, "{text:?}");
        }
        let format = opened_format("a\nb\r\nc\r\n", Encoding::Utf8, 0);
        assert_eq!(format.eol_label(), "CRLF (mixed)");
        assert_eq!(format.saved().eol_label(), "CRLF");
        assert_eq!(format.with_eol(Eol::Lf).eol_label(), "LF");
    }

    #[test]
    fn bl060_utf16_without_a_bom_is_saved_without_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt");
        let bytes = [b'a', 0, 13, 0, 10, 0, b'b', 0];
        fs::write(&path, bytes).unwrap();
        let open = || {
            let Opened::Text { text, format, .. } =
                open_with_preferred_encoding(&path, Some(Encoding::Utf16Le), || false, |_, _| {})
                    .unwrap()
            else {
                panic!()
            };
            (text, format)
        };
        let (text, format) = open();
        save(&path, &text, format, None).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        save(&path, &text, format.with_encoding(Encoding::Utf16Be), None).unwrap();
        assert_eq!(fs::read(&path).unwrap(), [0, b'a', 0, 13, 0, 10, 0, b'b']);
        // A format kept through UTF-8 is an ordinary UTF-16 file again.
        let format = format.with_encoding(Encoding::Utf8).saved();
        save(&path, "a", format.with_encoding(Encoding::Utf16Le), None).unwrap();
        assert_eq!(fs::read(&path).unwrap(), [0xff, 0xfe, b'a', 0]);
        assert!(!open().1.no_bom);
    }

    #[test]
    fn bl060_format_from_an_older_session_still_loads() {
        let format: FileFormat =
            serde_json::from_str(r#"{"encoding":"utf16le","eol":"crlf"}"#).unwrap();
        assert_eq!(format, FileFormat::new(Encoding::Utf16Le, Eol::CrLf));
    }

    fn icacls(path: &Path, args: &[&str]) {
        let output = std::process::Command::new("icacls")
            .arg(path)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "icacls {args:?}: {output:?}");
    }

    #[test]
    fn bl058_discarding_the_temporary_file_spares_a_renamed_document() {
        let dir = tempfile::tempdir().unwrap();
        let [tmp, doc] = ["t.tmp", "doc.txt"].map(|name| dir.path().join(name));
        fs::write(&tmp, "new text").unwrap();
        let discard = DeleteOnDrop::new(&tmp);
        assert!(discard.file.is_some());
        fs::rename(&tmp, &doc).unwrap();
        drop(discard);
        assert_eq!(fs::read_to_string(&doc).unwrap(), "new text");

        fs::write(&tmp, "unused").unwrap();
        drop(DeleteOnDrop::new(&tmp));
        assert!(!tmp.exists());
    }

    #[test]
    fn bl058_failed_save_leaves_no_temporary_file_when_deleting_is_not_allowed() {
        struct ResetAcl(PathBuf);
        impl Drop for ResetAcl {
            fn drop(&mut self) {
                let _ = std::process::Command::new("icacls")
                    .arg(&self.0)
                    .args(["/reset", "/T", "/C", "/Q"])
                    .output();
            }
        }
        let user = std::env::var("USERNAME").unwrap();
        for file_rights in ["(RX)", "(RX,W)"] {
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("folder");
            fs::create_dir(&folder).unwrap();
            let [path, other] = ["x.txt", "other.txt"].map(|name| folder.join(name));
            let _reset = ResetAcl(folder.clone());
            for file in [&path, &other] {
                fs::write(file, "old").unwrap();
                icacls(
                    file,
                    &[
                        "/inheritance:r",
                        "/grant:r",
                        &format!("{user}:{file_rights}"),
                    ],
                );
            }
            icacls(
                &folder,
                &[
                    "/inheritance:r",
                    "/grant:r",
                    &format!("{user}:(RX,WD,AD,WEA,WA)"),
                    "*S-1-3-0:(OI)(CI)(IO)F",
                ],
            );
            // An administrator with the restore privilege, as on GitHub's runners, may replace the
            // file whatever its permissions say. Then saving is right to succeed.
            let new = folder.join("new.tmp");
            fs::write(&new, "new").unwrap();
            if fs::rename(&new, &other).is_ok() {
                eprintln!("skipped: this account can replace a file it may not delete");
                return;
            }
            fs::remove_file(&new).unwrap();
            let stamp = Stamp::read(&path).unwrap();
            let stale = Stamp::MISSING;
            for expected in [&stamp, &stale] {
                assert!(save(&path, "new", FileFormat::default(), Some(expected)).is_err());
                assert_eq!(fs::read_to_string(&path).unwrap(), "old");
                assert_eq!(fs::read_dir(&folder).unwrap().count(), 2, "{file_rights}");
            }
        }
    }

    #[test]
    fn bl058_backup_is_kept_and_named_when_nothing_else_worked() {
        use windows_sys::Win32::Storage::FileSystem::LockFile;
        /// Locks the target against every write, and the backup against `keep`.
        struct Sabotage {
            path: PathBuf,
            lock: Option<File>,
        }
        impl Read for Sabotage {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let lock = File::open(&self.path)?;
                assert_ne!(
                    unsafe { LockFile(lock.as_raw_handle(), 0, 0, u32::MAX, 0) },
                    0
                );
                self.lock = Some(lock);
                let backup = backup_in(self.path.parent().unwrap()).unwrap();
                icacls(&backup, &["/deny", "*S-1-1-0:(WA)"]);
                buf[..3].copy_from_slice(b"new");
                Ok(3)
            }
        }
        impl Seek for Sabotage {
            fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
                Ok(3)
            }
        }
        fn backup_in(dir: &Path) -> Option<PathBuf> {
            fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| path.extension().is_some_and(|ext| ext == "bak"))
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt");
        fs::write(&path, "old").unwrap();
        let mut new = Sabotage {
            path: path.clone(),
            lock: None,
        };
        let err = write_in_place(&path, &mut new, None).unwrap_err();
        let backup = backup_in(dir.path()).expect("backup kept");
        assert_eq!(fs::read_to_string(&backup).unwrap(), "old");
        assert!(err.to_string().contains(&backup.display().to_string()));
    }

    #[test]
    fn bl060_paged_search_does_not_split_crlf_at_a_chunk_edge() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt");
        const MIB: usize = 1024 * 1024;
        let options = crate::search::SearchOptions {
            match_case: true,
            regex: false,
            whole_word: false,
        };
        for encoding in [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be] {
            let unit = if encoding == Encoding::Utf8 { 1 } else { 2 };
            let put = |bytes: &mut Vec<u8>, at: usize, text: &str| {
                for (i, b) in text.bytes().enumerate() {
                    let low = if encoding == Encoding::Utf16Be { 1 } else { 0 };
                    bytes[at + i * unit + low] = b;
                }
            };
            let mut bytes = Vec::new();
            for _ in 0..(LARGE_FILE_BYTES as usize + MIB) / unit {
                let word = u16::from(b'a');
                match encoding {
                    Encoding::Utf8 => bytes.push(b'a'),
                    Encoding::Utf16Le => bytes.extend(word.to_le_bytes()),
                    _ => bytes.extend(word.to_be_bytes()),
                }
            }
            // Mixed from the start, a CRLF across a chunk edge, and a lone CR at the very end.
            put(&mut bytes, 0, "\r\n\r");
            let edge = 2 * MIB - unit;
            put(&mut bytes, edge, "\r\n");
            put(&mut bytes, 4 * MIB - unit, "\r");
            let last = bytes.len() - unit;
            put(&mut bytes, last, "\r");
            fs::write(&path, &bytes).unwrap();
            let Opened::Large(mut file) =
                open_with_encoding(&path, Some(encoding), || false, |_, _| {}).unwrap()
            else {
                panic!()
            };
            assert!(file.format().mixed_eol());
            let all = file
                .find_all_with_progress("\n", options, 10, || false, |_, _| {})
                .unwrap();
            let offsets: Vec<_> = all.matches.iter().map(|m| m.offset as usize).collect();
            let expected = [0, 2 * unit, edge, 4 * MIB - unit, last];
            assert_eq!(offsets, expected, "{encoding:?}");
            let found = file
                .find_with_progress("a\n", 4 * unit as u64, options, || false, |_, _| {})
                .unwrap();
            assert_eq!(
                found,
                Some(((edge - unit) as u64, 3 * unit)),
                "{encoding:?}"
            );
        }
    }

    #[test]
    fn bl060_sample_ending_inside_a_crlf_is_not_mixed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt");
        let mut bytes = b"xx".to_vec();
        bytes.extend(b"abc\r\n".repeat(LARGE_FILE_BYTES as usize / 5 + 1));
        assert_eq!(&bytes[64 * 1024 - 1..64 * 1024 + 1], b"\r\n");
        fs::write(&path, bytes).unwrap();
        let Opened::Large(file) = open(&path).unwrap() else {
            panic!()
        };
        assert_eq!(file.format().eol_label(), "CRLF");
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
                    whole_word: false,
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
                    whole_word: false,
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
                    whole_word: false,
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
                    whole_word: false,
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
                    whole_word: false,
                },
                || false,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(re, Some(((cross + 2) as u64, block_crlf.len() - 2)));
    }

    #[test]
    fn aud015_latin1_and_win1252_paging_makes_strict_forward_progress() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("latin1.txt");
        let len = LARGE_FILE_BYTES as usize + 1;
        let mut bytes = vec![0xa3; len];
        // Mix CRLF right across the first PAGE_BYTES boundary.
        bytes[PAGE_BYTES as usize - 1] = b'\r';
        bytes[PAGE_BYTES as usize] = b'\n';
        fs::write(&path, &bytes).unwrap();

        let Opened::Large(mut file) =
            open_with_encoding(&path, Some(Encoding::Latin1), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        assert_eq!(file.format().encoding(), Encoding::Latin1);

        let first = file.page(0).unwrap();
        assert_eq!(first.start, 0);
        assert_eq!(first.end, PAGE_BYTES - 1);
        assert_eq!(first.text.chars().count(), PAGE_BYTES as usize - 1);
        assert!(first.text.chars().all(|c| c == '£'));

        let second = file.page(first.end).unwrap();
        assert_eq!(second.start, first.end);
        assert!(second.end > second.start);
        assert!(second.text.starts_with("\n£"));

        // Jumping inside a high-byte run starts at the exact requested offset without backtracking.
        let jumped = file.page(12_345).unwrap();
        assert_eq!(jumped.start, 12_345);
        assert_eq!(jumped.end, 12_345 + PAGE_BYTES);
        assert!(jumped.text.starts_with("£££"));

        // Walk all pages to EOF verifying strict forward progress and complete coverage.
        let mut cursor = 0u64;
        let mut pages = 0usize;
        while cursor < file.len() {
            let p = file.page(cursor).unwrap();
            assert!(p.end > p.start);
            assert!(!p.text.is_empty());
            cursor = p.end;
            pages += 1;
        }
        assert_eq!(cursor, file.len());
        assert!(pages >= 33);

        // Windows-1252 forced open & paging over 0x80..=0x9F bytes.
        let cp_path = dir.path().join("cp1252.txt");
        let mut cp_bytes = vec![0x80; len];
        cp_bytes[1] = 0x93;
        cp_bytes[2] = 0x94;
        fs::write(&cp_path, cp_bytes).unwrap();
        let Opened::Large(mut cp_file) =
            open_with_encoding(&cp_path, Some(Encoding::Windows1252), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        assert_eq!(cp_file.format().encoding(), Encoding::Windows1252);
        let cp_page = cp_file.page(0).unwrap();
        assert_eq!(cp_page.end, PAGE_BYTES);
        assert!(cp_page.text.starts_with("€\u{201C}\u{201D}€"));
    }

    #[test]
    fn aud015_truncated_large_file_errors_instead_of_zero_progress() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trunc.txt");
        fs::write(&path, vec![0xa3; LARGE_FILE_BYTES as usize + 1]).unwrap();
        let Opened::Large(mut file) =
            open_with_encoding(&path, Some(Encoding::Latin1), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        fs::write(&path, b"tiny").unwrap();
        let err = file
            .page(PAGE_BYTES)
            .err()
            .expect("must error on truncation");
        assert!(err.to_string().contains("truncated"));
    }

    #[test]
    fn aud013_map_raw_range_to_utf16_handles_crlf_utf16_astral_and_single_byte() {
        let dir = tempfile::tempdir().unwrap();

        // 1. CRLF duplicate hits
        let crlf_path = dir.path().join("crlf_jump.txt");
        let mut bytes = Vec::new();
        for _ in 0..100 {
            bytes.extend_from_slice(b"x\r\n");
        }
        let first_hit_raw = bytes.len() as u64;
        bytes.extend_from_slice(b"hit hit\r\n");
        bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
        fs::write(&crlf_path, bytes).unwrap();
        let Opened::Large(mut crlf_file) = open(&crlf_path).unwrap() else {
            panic!()
        };
        let page = crlf_file.page(0).unwrap();
        let found = crlf_file.find("hit", 0, || false).unwrap().unwrap();
        assert_eq!(found, first_hit_raw);
        assert_eq!(
            crlf_file
                .map_raw_range_to_utf16(&page, first_hit_raw, 3)
                .unwrap(),
            Some((200, 203))
        );
        assert_eq!(
            crlf_file
                .map_raw_range_to_utf16(&page, first_hit_raw + 4, 3)
                .unwrap(),
            Some((204, 207))
        );
        assert_eq!(
            crlf_file
                .map_raw_range_to_utf16(&page, page.end + 10, 3)
                .unwrap(),
            None
        );

        // 2. UTF-16 LE BOM + astral surrogate + CRLF
        let u16_path = dir.path().join("u16_jump.txt");
        let mut u16_bytes = vec![0xff, 0xfe];
        let prefix = "😀\r\nx ";
        for w in prefix.encode_utf16() {
            u16_bytes.extend_from_slice(&w.to_le_bytes());
        }
        let hit1_raw = u16_bytes.len() as u64;
        for w in "hit hit".encode_utf16() {
            u16_bytes.extend_from_slice(&w.to_le_bytes());
        }
        while u16_bytes.len() <= LARGE_FILE_BYTES as usize + 2 {
            u16_bytes.extend_from_slice(&[b' ', 0]);
        }
        fs::write(&u16_path, u16_bytes).unwrap();
        let Opened::Large(mut u16_file) = open(&u16_path).unwrap() else {
            panic!()
        };
        let u16_page = u16_file.page(0).unwrap();
        // "😀\nx " in UTF-16: 2 (😀) + 1 (\n) + 1 (x) + 1 (' ') = 5 code units.
        assert_eq!(
            u16_file
                .map_raw_range_to_utf16(&u16_page, hit1_raw, 6)
                .unwrap(),
            Some((5, 8))
        );
        assert_eq!(
            u16_file
                .map_raw_range_to_utf16(&u16_page, hit1_raw + 8, 6)
                .unwrap(),
            Some((9, 12))
        );

        // 3. UTF-8 astral + CRLF
        let u8_path = dir.path().join("u8_jump.txt");
        let mut u8_bytes = Vec::new();
        u8_bytes.extend_from_slice("😀\r\nhit".as_bytes());
        u8_bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
        fs::write(&u8_path, u8_bytes).unwrap();
        let Opened::Large(mut u8_file) = open(&u8_path).unwrap() else {
            panic!()
        };
        let u8_page = u8_file.page(0).unwrap();
        assert_eq!(
            u8_file.map_raw_range_to_utf16(&u8_page, 6, 3).unwrap(),
            Some((3, 6))
        );

        // 4. Latin-1 & Windows-1252 with CRLF
        let cp_path = dir.path().join("cp_jump.txt");
        let mut cp_bytes = vec![0x80, b'\r', b'\n', 0x93, b'h', b'i', b't', 0x94];
        cp_bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
        fs::write(&cp_path, &cp_bytes).unwrap();
        let Opened::Large(mut cp_file) =
            open_with_encoding(&cp_path, Some(Encoding::Windows1252), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        let cp_page = cp_file.page(0).unwrap();
        assert_eq!(
            cp_file.map_raw_range_to_utf16(&cp_page, 4, 3).unwrap(),
            Some((3, 6))
        );

        let Opened::Large(mut l1_file) =
            open_with_encoding(&cp_path, Some(Encoding::Latin1), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        let l1_page = l1_file.page(0).unwrap();
        assert_eq!(
            l1_file.map_raw_range_to_utf16(&l1_page, 4, 3).unwrap(),
            Some((3, 6))
        );
    }

    #[test]
    fn aud008_regex_respects_file_boundaries_anchors_and_long_cross_chunk_matches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("regex_bounds.txt");
        let len = LARGE_FILE_BYTES as usize + 1;
        let mut bytes = vec![b'a'; len];
        // Put Q right at the first 1 MiB chunk edge (1,048,575) and 'x' at actual EOF.
        bytes[1_048_575] = b'Q';
        bytes[len - 1] = b'x';
        fs::write(&path, &bytes).unwrap();

        let Opened::Large(mut file) = open(&path).unwrap() else {
            panic!()
        };
        let opts = crate::search::SearchOptions {
            match_case: true,
            regex: true,
            whole_word: false,
        };
        // Q\z must NOT match at the internal 1 MiB edge!
        assert_eq!(
            file.find_with_progress(r"Q\z", 0, opts, || false, |_, _| {})
                .unwrap(),
            None
        );
        assert_eq!(
            file.find_all_with_progress(r"Q\z", opts, 10, || false, |_, _| {})
                .unwrap()
                .total,
            0
        );
        // x\z MUST match at actual EOF.
        assert_eq!(
            file.find_with_progress(r"x\z", 0, opts, || false, |_, _| {})
                .unwrap(),
            Some((len as u64 - 1, 1))
        );

        // \A must only match at file start, never at start > bom or internal chunk boundaries.
        let path2 = dir.path().join("regex_anchors.txt");
        let mut b2 = vec![b'z'; len];
        b2[0..5].copy_from_slice(b"first");
        b2[983_040..983_046].copy_from_slice(b"second"); // at 1 MiB - 64 KiB carry boundary
        b2[1_048_575] = b'\n';
        b2[1_048_576..1_048_582].copy_from_slice(b"lineup");
        b2[2_097_150..2_097_157].copy_from_slice(b"tailend");
        b2[2_097_157] = b'X';
        b2[3_145_720..3_145_726].copy_from_slice(b"endlfX");
        b2[3_145_725] = b'\n';
        // Cross-boundary match longer than 64 KiB carry (80,000 bytes spanning 4 MiB edge)
        let cross_start = 4 * 1024 * 1024 - 40_000;
        let cross_end = 4 * 1024 * 1024 + 40_000;
        b2[cross_start] = b'A';
        for byte in &mut b2[cross_start + 1..cross_end] {
            *byte = b'm';
        }
        b2[cross_end] = b'B';
        fs::write(&path2, &b2).unwrap();

        let Opened::Large(mut f2) = open(&path2).unwrap() else {
            panic!()
        };
        assert_eq!(
            f2.find_with_progress(r"\Afirst", 0, opts, || false, |_, _| {})
                .unwrap(),
            Some((0, 5))
        );
        assert_eq!(
            f2.find_with_progress(r"\Asecond", 0, opts, || false, |_, _| {})
                .unwrap(),
            None
        );
        assert_eq!(
            f2.find_with_progress(r"\Asecond", 983_040, opts, || false, |_, _| {})
                .unwrap(),
            None
        );
        assert_eq!(
            f2.find_with_progress(r"\Alineup", 1_048_576, opts, || false, |_, _| {})
                .unwrap(),
            None
        );
        // ^lineup is preceded by \n at 1,048,575 -> matches!
        assert_eq!(
            f2.find_with_progress(r"^lineup", 1_048_576, opts, || false, |_, _| {})
                .unwrap(),
            Some((1_048_576, 6))
        );
        // ^second is preceded by 'z' -> does not match!
        assert_eq!(
            f2.find_with_progress(r"^second", 983_040, opts, || false, |_, _| {})
                .unwrap(),
            None
        );
        // tailend$ followed by 'X' at 2 MiB boundary -> does NOT match!
        assert_eq!(
            f2.find_with_progress(r"tailend$", 0, opts, || false, |_, _| {})
                .unwrap(),
            None
        );
        // endlf$ followed by '\n' -> matches!
        assert_eq!(
            f2.find_with_progress(r"endlf$", 0, opts, || false, |_, _| {})
                .unwrap(),
            Some((3_145_720, 5))
        );
        // Cross-boundary match longer than 64 KiB carry (>80,000 bytes).
        assert_eq!(
            f2.find_with_progress(r"Am+B", 0, opts, || false, |_, _| {})
                .unwrap(),
            Some((cross_start as u64, cross_end - cross_start + 1))
        );
        let all_long = f2
            .find_all_with_progress(r"Am+B", opts, 10, || false, |_, _| {})
            .unwrap();
        assert_eq!(all_long.total, 1);
        assert_eq!(all_long.matches[0].offset, cross_start as u64);

        // Empty matches (^ on newlines) do not stall or duplicate across chunks.
        let empty_hits = f2
            .find_all_with_progress(r"^", opts, 10, || false, |_, _| {})
            .unwrap();
        assert_eq!(empty_hits.total, 3);
        assert_eq!(empty_hits.matches[0].offset, 0);
        assert_eq!(empty_hits.matches[1].offset, 1_048_576);
        assert_eq!(empty_hits.matches[2].offset, 3_145_726);
    }

    #[test]
    fn windows1252_encoding_eol_and_unrepresentable_counts() {
        assert_eq!(Encoding::ALL.len(), 6);
        assert_eq!(Eol::ALL.len(), 3);
        let fmt = FileFormat::new(Encoding::Windows1252, Eol::CrLf);
        assert_eq!(fmt.encoding(), Encoding::Windows1252);
        assert_eq!(fmt.eol(), Eol::CrLf);
        assert_eq!(fmt.label(), "Windows-1252");
        assert_eq!(fmt.eol_label(), "CRLF");
        assert_eq!(fmt.with_encoding(Encoding::Latin1).label(), "ISO-8859-1");
        assert_eq!(fmt.with_eol(Eol::Lf).eol_label(), "LF");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("win1252.txt");
        // Test full CP1252 special range plus undefined 0x81,0x8D,0x8F,0x90,0x9D.
        let raw = vec![
            0x80, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8e, 0x91,
            0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0x9b, 0x9c, 0x9e, 0x9f, b'\r',
            b'\n', 0xa3, 0xff,
        ];
        fs::write(&path, &raw).unwrap();
        let Opened::Text {
            text,
            format,
            stamp,
        } = open_with_encoding(&path, Some(Encoding::Windows1252), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        assert_eq!(format.encoding(), Encoding::Windows1252);
        assert_eq!(format.eol(), Eol::CrLf);
        assert_eq!(text, "€‚ƒ„…†‡ˆ‰Š‹ŒŽ‘’“”•–—˜™š›œžŸ\n£ÿ");
        assert_eq!(count_unrepresentable_chars(&text, Encoding::Windows1252), 0);
        // In ISO-8859-1, €..Ÿ (27 chars) are unrepresentable; £ and ÿ are representable.
        assert_eq!(count_unrepresentable_chars(&text, Encoding::Latin1), 27);
        assert_eq!(count_unrepresentable_chars("€😀", Encoding::Windows1252), 1);
        assert_eq!(count_unrepresentable_chars("€😀", Encoding::Utf8), 0);

        // Save back and verify exact byte round-trip.
        save(&path, &text, format, Some(&stamp)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), raw);

        // Undefined 0x81, 0x8D, 0x8F, 0x90, 0x9D consistently decode to U+FFFD and count as unrepresentable.
        let undef_path = dir.path().join("undef.txt");
        fs::write(&undef_path, [0x81, 0x8d, 0x8f, 0x90, 0x9d]).unwrap();
        let Opened::Text { text: undef, .. } = open_with_encoding(
            &undef_path,
            Some(Encoding::Windows1252),
            || false,
            |_, _| {},
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(undef, "\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}");
        assert_eq!(
            count_unrepresentable_chars(&undef, Encoding::Windows1252),
            5
        );

        // Large-file declaration sniffing distinguishes Windows-1252 / CP1252 from ISO-8859-1.
        let big_cp = dir.path().join("big_cp1252.html");
        let mut big_bytes = b"<meta charset=windows-1252>\x80".to_vec();
        big_bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
        fs::write(&big_cp, big_bytes).unwrap();
        let Opened::Large(mut big_f) = open(&big_cp).unwrap() else {
            panic!()
        };
        assert_eq!(big_f.format().encoding(), Encoding::Windows1252);
        assert!(big_f.page(0).unwrap().text.contains('€'));

        let big_cp2 = dir.path().join("big_cp1252_xml.xml");
        let mut big_bytes2 = b"<?xml version='1.0' encoding='cp1252'?>\x80".to_vec();
        big_bytes2.resize(LARGE_FILE_BYTES as usize + 64, b' ');
        fs::write(&big_cp2, big_bytes2).unwrap();
        let Opened::Large(big_f2) = open(&big_cp2).unwrap() else {
            panic!()
        };
        assert_eq!(big_f2.format().encoding(), Encoding::Windows1252);
    }

    #[test]
    fn text_stats_and_plain_text_sql_detection() {
        assert_eq!(count_text_stats(""), TextStats::default());
        assert_eq!(
            count_text_stats("   \t\n  "),
            TextStats {
                words: 0,
                chars: 7,
                utf16_units: 7,
                lines: 2,
                non_whitespace_chars: 0,
            }
        );
        assert_eq!(
            count_text_stats("Hello, 😀!\r\nSecond\tline e\u{0301}"),
            TextStats {
                words: 5,
                chars: 25,
                utf16_units: 26,
                lines: 2,
                non_whitespace_chars: 20,
            }
        );

        assert_eq!(Language::detect_content("UPDATE shopping list"), None);
        assert_eq!(
            Language::detect_content("UPDATE users SET active = 1"),
            Some(Language::Sql)
        );
        assert_eq!(
            Language::detect_content("UPDATE users\nSET active = 1"),
            Some(Language::Sql)
        );
    }

    #[test]
    fn bl002_and_bl004_probe_and_open_legacy_and_bomless_utf16() {
        let dir = tempfile::tempdir().unwrap();

        // BL-002: synthetic Windows-1252 smart punctuation + copyright (no BOM, no NUL)
        let win1252_path = dir.path().join("license.txt");
        let raw = b"Don\x92t copy \x93Lightpad\x94 \xA9 2026\r\n";
        fs::write(&win1252_path, raw).unwrap();
        assert!(open(&win1252_path).is_err());
        assert_eq!(
            probe_open_failure(&win1252_path),
            Some(OpenEncodingHint::LegacySingleByte)
        );
        let Opened::Text { text, format, .. } = open_with_encoding(
            &win1252_path,
            Some(Encoding::Windows1252),
            || false,
            |_, _| {},
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(format.encoding(), Encoding::Windows1252);
        assert_eq!(
            text,
            "Don\u{2019}t copy \u{201C}Lightpad\u{201D} \u{00A9} 2026\n"
        );
        let saved_path = dir.path().join("license_saved.txt");
        save(&saved_path, &text, format, None).unwrap();
        assert_eq!(fs::read(&saved_path).unwrap(), raw);

        // Valid UTF-8 opens directly
        let utf8_path = dir.path().join("valid.txt");
        fs::write(&utf8_path, "Hello “world” ©\n").unwrap();
        assert!(open(&utf8_path).is_ok());

        // BL-004: BOM-less UTF-16 LE and UTF-16 BE
        let le_path = dir.path().join("bomless_le.txt");
        fs::write(&le_path, [0x48, 0x00, 0x69, 0x00, 0x21, 0x00]).unwrap();
        assert!(open(&le_path).is_err());
        assert_eq!(
            probe_open_failure(&le_path),
            Some(OpenEncodingHint::BomlessUtf16 {
                suggested: Encoding::Utf16Le
            })
        );
        let Opened::Text { text, format, .. } =
            open_with_encoding(&le_path, Some(Encoding::Utf16Le), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        assert_eq!(format.encoding(), Encoding::Utf16Le);
        assert_eq!(text, "Hi!");

        let be_path = dir.path().join("bomless_be.txt");
        fs::write(&be_path, [0x00, 0x48, 0x00, 0x69, 0x00, 0x21]).unwrap();
        assert!(open(&be_path).is_err());
        assert_eq!(
            probe_open_failure(&be_path),
            Some(OpenEncodingHint::BomlessUtf16 {
                suggested: Encoding::Utf16Be
            })
        );
        let Opened::Text { text, format, .. } =
            open_with_encoding(&be_path, Some(Encoding::Utf16Be), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        assert_eq!(format.encoding(), Encoding::Utf16Be);
        assert_eq!(text, "Hi!");

        // Odd length, malformed surrogates, and binary with NUL words are rejected
        let odd_path = dir.path().join("odd.bin");
        fs::write(&odd_path, [0x48, 0x00, 0x69]).unwrap();
        assert_eq!(probe_open_failure(&odd_path), None);
        assert!(
            open_with_encoding(&odd_path, Some(Encoding::Utf16Le), || false, |_, _| {}).is_err()
        );

        let bad_surrogate = dir.path().join("bad_surr.bin");
        fs::write(&bad_surrogate, [0xD8, 0xD8, 0x41, 0x00]).unwrap();
        assert_eq!(probe_open_failure(&bad_surrogate), None);
        assert!(
            open_with_encoding(&bad_surrogate, Some(Encoding::Utf16Le), || false, |_, _| {})
                .is_err()
        );

        let bin_path = dir.path().join("binary.bin");
        fs::write(&bin_path, [0x7F, b'E', b'L', b'F', 0x00, 0x00, 0x01, 0x02]).unwrap();
        assert_eq!(probe_open_failure(&bin_path), None);
    }

    fn search_opts(regex: bool, whole_word: bool) -> crate::search::SearchOptions {
        crate::search::SearchOptions {
            match_case: false,
            regex,
            whole_word,
        }
    }

    fn encode_utf16(text: &str, enc: Encoding) -> Vec<u8> {
        text.encode_utf16()
            .flat_map(|w| {
                if enc == Encoding::Utf16Le {
                    w.to_le_bytes()
                } else {
                    w.to_be_bytes()
                }
            })
            .collect()
    }

    /// A paged file with a line break or `Needle` split by each 1 MiB chunk edge, and the
    /// exact raw offsets where `Needle` was written.
    fn chunk_edge_file(enc: Encoding, dir: &Path) -> (LargeFile, Vec<u64>) {
        let utf16 = matches!(enc, Encoding::Utf16Le | Encoding::Utf16Be);
        let enc_bytes = |text: &str| match enc {
            Encoding::Utf16Le | Encoding::Utf16Be => encode_utf16(text, enc),
            Encoding::Windows1252 => text
                .chars()
                .map(|c| encode_windows1252_char(c).unwrap())
                .collect(),
            _ => text.as_bytes().to_vec(),
        };
        let line = enc_bytes("caf\u{e9} plain filler\r\n");
        let hit = enc_bytes("\r\nNeedle\r\n");
        let skip = if utf16 { 4 } else { 2 };
        let mut bytes = match enc {
            Encoding::Utf16Le => vec![0xff, 0xfe],
            Encoding::Utf16Be => vec![0xfe, 0xff],
            _ => Vec::new(),
        };
        let mut offsets = Vec::new();
        let mib = 1024 * 1024;
        let unit = if utf16 { 2 } else { 1 };
        for chunk in 1..=4usize {
            // Shift the hit by one code unit per chunk so CR, LF and the word all get split.
            let at = chunk * mib + bytes.len().min(2) * usize::from(utf16) - unit * chunk;
            while bytes.len() + line.len() <= at {
                bytes.extend_from_slice(&line);
            }
            while bytes.len() < at {
                bytes.extend_from_slice(&enc_bytes(" "));
            }
            offsets.push((bytes.len() + skip) as u64);
            bytes.extend_from_slice(&hit);
            if chunk == 3 && matches!(enc, Encoding::Utf8) {
                bytes.extend_from_slice(b"\xff\xe2\x82 bad \xf0\x9f\r\n");
            }
        }
        while bytes.len() < 4 * mib + 100_000 {
            bytes.extend_from_slice(&line);
        }
        let path = dir.join("edges.log");
        fs::write(&path, bytes).unwrap();
        let file = LargeFile {
            tail: Vec::new(),
            len: fs::metadata(&path).unwrap().len(),
            file: File::open(&path).unwrap(),
            encoding: enc,
            bom: if utf16 { 2 } else { 0 },
            format: FileFormat::new(enc, Eol::CrLf),
        };
        (file, offsets)
    }

    #[test]
    fn bl053_bl054_paged_search_finds_every_match_in_every_encoding_and_mode() {
        for enc in [
            Encoding::Utf16Le,
            Encoding::Utf16Be,
            Encoding::Utf8,
            Encoding::Windows1252,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (mut file, offsets) = chunk_edge_file(enc, dir.path());
            for (needle, opts) in [
                ("needle", search_opts(false, false)),
                ("needle", search_opts(false, true)),
                ("^needle$", search_opts(true, false)),
            ] {
                let all = file
                    .find_all_with_progress(needle, opts, 100, || false, |_, _| {})
                    .unwrap();
                let found: Vec<_> = all.matches.iter().map(|m| m.offset).collect();
                assert_eq!(found, offsets, "{enc:?} {needle}");
                assert_eq!(all.total, offsets.len());

                let mut from = 0;
                for &offset in &offsets {
                    let (at, len) = file
                        .find_with_progress(needle, from, opts, || false, |_, _| {})
                        .unwrap()
                        .unwrap();
                    assert_eq!(at, offset, "{enc:?} {needle}");
                    from = at + len as u64;
                }
            }
        }
    }

    #[test]
    fn bl054_norm_steps_match_a_full_decode_and_stay_linear() {
        // Every window of awkward bytes must step exactly like decoding the whole buffer.
        let alphabet: [&[u8]; 9] = [
            b"a",
            b"\r",
            b"\n",
            b"\xc3\xa9",
            b"\xe2\x82",
            b"\xf0\x9f\x98\x80",
            b"\xf0\x9f",
            b"\xff",
            b"\xed\xa0\x80",
        ];
        let n = alphabet.len();
        for code in 0..n.pow(4) {
            let mut raw = Vec::new();
            let mut rest = code;
            for _ in 0..4 {
                raw.extend_from_slice(alphabet[rest % n]);
                rest /= n;
            }
            for enc in [Encoding::Utf8, Encoding::Latin1, Encoding::Windows1252] {
                let text = normalize(decode_large_slice(&raw, enc).unwrap().0);
                let (mut ri, mut chars) = (0, text.chars());
                while let Some((step, utf8, utf16)) = next_norm_step(&raw, ri, enc) {
                    let ch = chars.next().unwrap();
                    assert_eq!((utf8, utf16), (ch.len_utf8(), ch.len_utf16()), "{raw:x?}");
                    ri += step;
                }
                assert_eq!((ri, chars.next()), (raw.len(), None), "{raw:x?}");
            }
        }

        // Quadratic stepping needs minutes here; linear stepping needs milliseconds.
        let raw = b"INFO nothing to see here at all\r\n".repeat(64 * 1024);
        let mut mapper = NormToRawMapper::new(&raw, Encoding::Utf8, false);
        let started = std::time::Instant::now();
        let lines = raw.len() / 33;
        for line in (0..=lines).step_by(256) {
            assert_eq!(mapper.advance_to_norm(line * 32), line * 33);
            assert!(started.elapsed() < Duration::from_secs(10), "not linear");
        }
    }

    #[test]
    fn bl054_regex_search_cancels_between_matches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("many.log");
        fs::write(&path, b"hit\r\n".repeat(LARGE_FILE_BYTES as usize / 5 + 64)).unwrap();
        let Opened::Large(mut file) = open(&path).unwrap() else {
            panic!()
        };
        let polls = std::cell::Cell::new(0);
        let progress = std::cell::Cell::new(0);
        let err = file
            .find_all_with_progress(
                "hit",
                search_opts(false, true),
                10,
                || {
                    polls.set(polls.get() + 1);
                    polls.get() > 5
                },
                |_, _| progress.set(progress.get() + 1),
            )
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert_eq!(progress.get(), 0, "cancel waited for the end of a chunk");
    }

    #[test]
    fn bl059_stray_nul_is_not_utf16_and_paged_files_show_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nul.log");
        let log = "2026-12-22 INFO service started ok\n";

        // Small text files with NULs are refused rather than opened as gibberish: RichEdit
        // cannot hold a NUL, so an editable buffer could not be saved back intact.
        for (body, at) in [
            (log.repeat(40).into_bytes(), 300),
            (log.repeat(40).into_bytes(), 301),
            (log.repeat(4000).into_bytes(), 100_000),
            ("Привет, мир: журнал\n".repeat(40).into_bytes(), 200),
            (b"caf\xe9 ferm\xe9 le lundi\n".repeat(40), 21),
        ] {
            let mut body = body;
            let at = at + body[at..].iter().position(|&b| b == b' ').unwrap();
            body[at] = 0;
            if body.len() % 2 == 1 {
                body.push(b'\n');
            }
            fs::write(&path, &body).unwrap();
            assert!(open(&path).is_err());
            assert_eq!(probe_open_failure(&path), None, "{at}");
        }

        // Genuine BOM-less UTF-16 is still recognised.
        for text in [
            "Hello, world\r\n",
            "这是一个测试文件，里面有中文。\r\n第二行\r\n",
            "これはテストです。もののけのことをかんがえていた\r\n",
            "Привет, мир: журнал\r\nвторая строка\r\n",
        ] {
            for enc in [Encoding::Utf16Le, Encoding::Utf16Be] {
                fs::write(&path, encode_utf16(text, enc)).unwrap();
                assert!(open(&path).is_err());
                assert_eq!(
                    probe_open_failure(&path),
                    Some(OpenEncodingHint::BomlessUtf16 { suggested: enc }),
                    "{enc:?} {text}"
                );
            }
        }

        // The whole of a small file is probed, not just the first 64 KiB.
        let mut late = log.repeat(4000).into_bytes();
        late[100_000] = 0x93;
        fs::write(&path, &late).unwrap();
        assert_eq!(
            probe_open_failure(&path),
            Some(OpenEncodingHint::LegacySingleByte)
        );

        // Paged files are read-only, so NULs show as U+FFFD in the sample and beyond it.
        let mut big = log
            .repeat(LARGE_FILE_BYTES as usize / log.len() + 64)
            .into_bytes();
        let deep = 3 * 1024 * 1024;
        big[300] = 0;
        big[deep] = 0;
        big[deep + 1..deep + 8].copy_from_slice(b"needle ");
        fs::write(&path, &big).unwrap();
        let Opened::Large(mut file) = open(&path).unwrap() else {
            panic!()
        };
        let first = file.page(0).unwrap();
        assert_eq!(first.text.chars().nth(300), Some('\u{fffd}'));
        let page = file.page(deep as u64).unwrap();
        assert!(page.text.starts_with("\u{fffd}needle"));
        assert!(!page.text.contains('\0'));
        assert_eq!(
            file.map_raw_range_to_utf16(&page, deep as u64 + 1, 6)
                .unwrap(),
            Some((1, 7))
        );
        for opts in [search_opts(false, true), search_opts(false, false)] {
            let all = file
                .find_all_with_progress("needle", opts, 10, || false, |_, _| {})
                .unwrap();
            assert_eq!(all.total, 1);
            assert_eq!(all.matches[0].offset, deep as u64 + 1);
            assert!(all.matches[0].snippet.contains("\u{fffd}needle"));
        }

        // Large BOM-less UTF-16 still gets its hint, and mostly-NUL data is still refused.
        fs::write(
            &path,
            encode_utf16(
                &log.repeat(LARGE_FILE_BYTES as usize / 64),
                Encoding::Utf16Le,
            ),
        )
        .unwrap();
        assert!(open(&path).is_err());
        assert_eq!(
            probe_open_failure(&path),
            Some(OpenEncodingHint::BomlessUtf16 {
                suggested: Encoding::Utf16Le
            })
        );
        fs::write(&path, vec![0; LARGE_FILE_BYTES as usize + 2]).unwrap();
        assert!(open(&path).is_err());
        assert_eq!(probe_open_failure(&path), None);
    }

    #[test]
    fn bl005_declared_legacy_encodings_consistent_across_8mib_and_precedence() {
        let dir = tempfile::tempdir().unwrap();

        // XML windows-1252 with 0x93 below and above 8 MiB
        let xml_small = dir.path().join("small_1252.xml");
        let mut small_bytes =
            b"<?xml version=\"1.0\" encoding=\"windows-1252\"?><t>\x93hi\x94</t>".to_vec();
        fs::write(&xml_small, &small_bytes).unwrap();
        let Opened::Text { text, format, .. } = open(&xml_small).unwrap() else {
            panic!()
        };
        assert_eq!(format.encoding(), Encoding::Windows1252);
        assert!(text.contains("\u{201C}hi\u{201D}"));

        let xml_large = dir.path().join("large_1252.xml");
        small_bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
        fs::write(&xml_large, &small_bytes).unwrap();
        let Opened::Large(mut lf) = open(&xml_large).unwrap() else {
            panic!()
        };
        assert_eq!(lf.format().encoding(), Encoding::Windows1252);
        assert!(lf.page(0).unwrap().text.contains("\u{201C}hi\u{201D}"));

        // XML iso-8859-1 with 0xE9 below and above 8 MiB
        let iso_small = dir.path().join("small_iso.xml");
        let mut iso_bytes = b"<?xml version='1.0' encoding='ISO-8859-1'?><t>caf\xe9</t>".to_vec();
        fs::write(&iso_small, &iso_bytes).unwrap();
        let Opened::Text { text, format, .. } = open(&iso_small).unwrap() else {
            panic!()
        };
        assert_eq!(format.encoding(), Encoding::Latin1);
        assert!(text.contains("caf\u{00E9}"));

        let iso_large = dir.path().join("large_iso.xml");
        iso_bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
        fs::write(&iso_large, &iso_bytes).unwrap();
        let Opened::Large(mut iso_lf) = open(&iso_large).unwrap() else {
            panic!()
        };
        assert_eq!(iso_lf.format().encoding(), Encoding::Latin1);
        assert!(iso_lf.page(0).unwrap().text.contains("caf\u{00E9}"));

        // BOM takes precedence over declared XML encoding
        let bom_xml = dir.path().join("bom_wins.xml");
        let mut bom_bytes = vec![0xEF, 0xBB, 0xBF];
        bom_bytes.extend_from_slice(
            "<?xml version=\"1.0\" encoding=\"windows-1252\"?><t>café</t>".as_bytes(),
        );
        fs::write(&bom_xml, &bom_bytes).unwrap();
        let Opened::Text { text, format, .. } = open(&bom_xml).unwrap() else {
            panic!()
        };
        assert_eq!(format.encoding(), Encoding::Utf8Bom);
        assert!(text.contains("café"));

        // Manual override takes precedence over declared XML encoding
        let Opened::Text { format, .. } =
            open_with_encoding(&xml_small, Some(Encoding::Latin1), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        assert_eq!(format.encoding(), Encoding::Latin1);

        // Plain UTF-8 log mentioning charset=windows-1252 stays UTF-8 below and above 8 MiB
        let log_small = dir.path().join("log_small.log");
        let mut log_bytes =
            "2026-12-20 INFO header Content-Type: text/html; charset=windows-1252 café\n"
                .as_bytes()
                .to_vec();
        fs::write(&log_small, &log_bytes).unwrap();
        let Opened::Text { text, format, .. } = open(&log_small).unwrap() else {
            panic!()
        };
        assert_eq!(format.encoding(), Encoding::Utf8);
        assert!(text.contains("café"));

        let log_large = dir.path().join("log_large.log");
        log_bytes.resize(LARGE_FILE_BYTES as usize + 64, b'a');
        fs::write(&log_large, &log_bytes).unwrap();
        let Opened::Large(log_lf) = open(&log_large).unwrap() else {
            panic!()
        };
        assert_eq!(log_lf.format().encoding(), Encoding::Utf8);
    }

    #[test]
    fn bl006_paged_windows1252_ambiguity_before_and_after_sample() {
        let dir = tempfile::tempdir().unwrap();
        let len = LARGE_FILE_BYTES as usize + 64;

        // 1. Undeclared 0x93/0x94 within first 64 KiB fails UTF-8 instead of silently becoming Latin-1
        let early = dir.path().join("early_1252.txt");
        let mut bytes = vec![b'a'; len];
        bytes[100] = 0x93;
        bytes[101] = b'X';
        bytes[102] = 0x94;
        fs::write(&early, &bytes).unwrap();
        assert!(open(&early).is_err());
        assert_eq!(
            probe_open_failure(&early),
            Some(OpenEncodingHint::LegacySingleByte)
        );
        let Opened::Large(mut lf) =
            open_with_encoding(&early, Some(Encoding::Windows1252), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        assert_eq!(lf.format().encoding(), Encoding::Windows1252);
        let p = lf.page(0).unwrap();
        assert!(!p.had_invalid_utf8);
        assert!(p.text.contains("\u{201C}X\u{201D}"));

        // 2. Undeclared 0x93/0x94 after 64 KiB sample flags had_invalid_utf8 on that page
        //    and uses U+FFFD (not Latin-1 C1 control chars); reopening as Windows-1252 makes
        //    display, encoding label, and search consistent.
        let late = dir.path().join("late_1252.txt");
        let mut late_bytes = vec![b'a'; len];
        let pos = (PAGE_BYTES as usize) + 1024;
        late_bytes[pos] = 0x93;
        late_bytes[pos + 1] = b'Q';
        late_bytes[pos + 2] = 0x94;
        fs::write(&late, &late_bytes).unwrap();
        let Opened::Large(mut utf8_lf) = open(&late).unwrap() else {
            panic!()
        };
        assert_eq!(utf8_lf.format().encoding(), Encoding::Utf8);
        let p0 = utf8_lf.page(0).unwrap();
        assert!(!p0.had_invalid_utf8);
        let p_late = utf8_lf.page(pos as u64).unwrap();
        assert!(p_late.had_invalid_utf8);
        assert!(p_late.text.contains("\u{FFFD}Q\u{FFFD}"));
        assert!(!p_late.text.contains('\u{0093}'));

        let Opened::Large(mut cp_lf) =
            open_with_encoding(&late, Some(Encoding::Windows1252), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        assert_eq!(cp_lf.format().encoding(), Encoding::Windows1252);
        let p_cp = cp_lf.page(pos as u64).unwrap();
        assert!(!p_cp.had_invalid_utf8);
        assert!(p_cp.text.contains("\u{201C}Q\u{201D}"));
        let hit = cp_lf.find("\u{201C}Q\u{201D}", 0, || false).unwrap();
        assert_eq!(hit, Some(pos as u64));
    }

    #[test]
    fn bl008_paged_literal_search_does_not_substitute_question_mark() {
        let dir = tempfile::tempdir().unwrap();
        let len = LARGE_FILE_BYTES as usize + 64;

        for enc in [Encoding::Latin1, Encoding::Windows1252] {
            let path = dir.path().join(format!("search_{enc:?}.txt"));
            let mut bytes = vec![b' '; len];
            bytes[100..103].copy_from_slice(b"A?B");
            // "café" in both Latin-1 and Windows-1252 is b"caf\xe9"
            bytes[200..204].copy_from_slice(b"caf\xe9");
            if enc == Encoding::Windows1252 {
                // "€9"
                bytes[300..302].copy_from_slice(&[0x80, b'9']);
            }
            fs::write(&path, &bytes).unwrap();
            let Opened::Large(mut lf) =
                open_with_encoding(&path, Some(enc), || false, |_, _| {}).unwrap()
            else {
                panic!()
            };
            // Unencodable query must NOT match A?B
            assert_eq!(lf.find("A\u{6F22}B", 0, || false).unwrap(), None);
            let all = lf
                .find_all_with_progress(
                    "A\u{6F22}B",
                    crate::search::SearchOptions::default(),
                    100,
                    || false,
                    |_, _| {},
                )
                .unwrap();
            assert_eq!(all.total, 0);
            assert!(all.matches.is_empty());

            // Literal ? still matches A?B
            assert_eq!(lf.find("A?B", 0, || false).unwrap(), Some(100));
            // Supported accented query still matches
            assert_eq!(lf.find("caf\u{00E9}", 0, || false).unwrap(), Some(200));
            if enc == Encoding::Windows1252 {
                assert_eq!(lf.find("\u{20AC}9", 0, || false).unwrap(), Some(300));
            }
        }
    }

    #[test]
    fn bl009_reopen_utf8_bom_as_plain_utf8_strips_signature_only() {
        let dir = tempfile::tempdir().unwrap();

        // Editable file: BOM + interior U+FEFF
        let path = dir.path().join("signed.txt");
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice("hello\u{FEFF}world".as_bytes());
        fs::write(&path, &bytes).unwrap();

        let Opened::Text { text, format, .. } =
            open_with_encoding(&path, Some(Encoding::Utf8), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        assert_eq!(format.encoding(), Encoding::Utf8);
        assert_eq!(text, "hello\u{FEFF}world");
        assert!(!text.starts_with('\u{FEFF}'));

        let saved = dir.path().join("plain.txt");
        save(&saved, &text, format, None).unwrap();
        let written = fs::read(&saved).unwrap();
        assert!(!written.starts_with(&[0xEF, 0xBB, 0xBF]));
        assert_eq!(written, "hello\u{FEFF}world".as_bytes());

        // Paged file: BOM skipped, bom() == 3, page starts at byte 3 without U+FEFF
        let big = dir.path().join("signed_big.txt");
        let mut big_bytes = vec![0xEF, 0xBB, 0xBF];
        big_bytes.extend_from_slice("A\u{FEFF}B".as_bytes());
        big_bytes.resize(LARGE_FILE_BYTES as usize + 64, b'x');
        fs::write(&big, &big_bytes).unwrap();
        let Opened::Large(mut lf) =
            open_with_encoding(&big, Some(Encoding::Utf8), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        assert_eq!(lf.format().encoding(), Encoding::Utf8);
        assert_eq!(lf.bom(), 3);
        let p = lf.page(0).unwrap();
        assert_eq!(p.start, 3);
        assert!(p.text.starts_with("A\u{FEFF}B"));
    }

    #[test]
    fn bl007_preferred_encoding_preserves_legacy_and_honors_changed_boms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("quotes.txt");
        fs::write(&path, b"\x93smart\x94").unwrap();

        let Opened::Text { text, format, .. } =
            open_with_preferred_encoding(&path, Some(Encoding::Windows1252), || false, |_, _| {})
                .unwrap()
        else {
            panic!()
        };
        assert_eq!(format.encoding(), Encoding::Windows1252);
        assert_eq!(text, "\u{201C}smart\u{201D}");

        // File externally rewritten with a UTF-8 BOM: BOM wins over previous Windows-1252
        let mut bom_utf8 = vec![0xEF, 0xBB, 0xBF];
        bom_utf8.extend_from_slice("“smart”".as_bytes());
        fs::write(&path, &bom_utf8).unwrap();
        let Opened::Text { text, format, .. } =
            open_with_preferred_encoding(&path, Some(Encoding::Windows1252), || false, |_, _| {})
                .unwrap()
        else {
            panic!()
        };
        assert_eq!(format.encoding(), Encoding::Utf8Bom);
        assert_eq!(text, "\u{201C}smart\u{201D}");
    }

    /// Opens `path` while a writer appends `more` between the size check and the read.
    fn open_while_appending(path: &Path, enc: Option<Encoding>, more: &[u8]) -> io::Result<Opened> {
        let mut writer = fs::OpenOptions::new()
            .append(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)?;
        let mut pending = Some(more);
        open_with_encoding(
            path,
            enc,
            || false,
            |_, _| {
                if let Some(more) = pending.take() {
                    writer.write_all(more).unwrap();
                }
            },
        )
    }

    #[test]
    fn bl067_a_log_that_grows_while_opening_still_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        // The size seen first ends inside the euro sign.
        fs::write(&path, b"one\n\xe2\x82").unwrap();
        let before = Stamp::read(&path).unwrap();
        let opened = open_while_appending(&path, None, b"\xac\ntwo\n").unwrap();
        let Opened::Text { text, stamp, .. } = opened else {
            panic!()
        };
        assert_eq!(text, "one\n");
        // The tab knows it is behind, so a save cannot silently drop the new lines.
        assert_eq!(stamp, before);
        assert!(save(&path, "one\n", FileFormat::default(), Some(&stamp)).is_err());

        // A paged UTF-16 log caught halfway through a code unit.
        let mut bytes = vec![0xff, 0xfe];
        bytes.extend(encode_utf16("log line\r\n", Encoding::Utf16Le).repeat(500_000));
        bytes.push(b'x');
        let len = bytes.len() as u64;
        fs::write(&path, bytes).unwrap();
        let Opened::Large(mut file) = open_while_appending(&path, None, b"\0").unwrap() else {
            panic!()
        };
        assert_eq!(file.len(), len - 1);
        assert!(file.page(len - 201).unwrap().text.ends_with("log line\n"));
    }

    #[test]
    fn bl067_a_file_rewritten_while_opening_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        fs::write(&path, vec![b'a'; 200_000]).unwrap();
        let mut pending = true;
        let result = open_with_encoding(
            &path,
            None,
            || false,
            |done, _| {
                if done > 0 && std::mem::take(&mut pending) {
                    fs::write(&path, vec![b'b'; 300_000]).unwrap();
                }
            },
        );
        assert!(result.is_err());
    }

    #[test]
    fn bl067_cut_off_characters_are_left_out() {
        for text in ["a", "é", "€", "😀"] {
            let text = format!("x{text}");
            let bytes = text.as_bytes();
            for len in 2..=bytes.len() {
                let whole = if len == bytes.len() { len } else { 1 };
                assert_eq!(whole_chars(&bytes[..len], Encoding::Utf8), whole, "{text}");
            }
            for enc in [Encoding::Utf16Le, Encoding::Utf16Be] {
                let bytes = encode_utf16(&text, enc);
                for len in 2..=bytes.len() {
                    let whole = if len == bytes.len() { len } else { 2 };
                    assert_eq!(whole_chars(&bytes[..len], enc), whole, "{text}");
                }
            }
        }
        // Bytes that can never become a character stay, to be shown as such.
        assert_eq!(whole_chars(b"a\xff", Encoding::Utf8), 2);
        assert_eq!(whole_chars(b"\x80\x80\x80\x80", Encoding::Utf8), 4);
        assert_eq!(whole_chars(b"", Encoding::Utf8), 0);
    }

    #[test]
    fn bl067_following_shows_added_text_and_restarts() {
        let dir = tempfile::tempdir().unwrap();
        for enc in [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be] {
            let bytes = |text: &str| match enc {
                Encoding::Utf8 => text.as_bytes().to_vec(),
                _ => encode_utf16(text, enc),
            };
            let bom: &[u8] = match enc {
                Encoding::Utf16Le => &[0xff, 0xfe],
                Encoding::Utf16Be => &[0xfe, 0xff],
                _ => &[],
            };
            let path = dir.path().join("app.log");
            let mut all = bom.to_vec();
            let line = bytes("log line €\r\n");
            all.extend(line.repeat(LARGE_FILE_BYTES as usize / line.len() + 1));
            fs::write(&path, &all).unwrap();
            let append = |more: &[u8]| {
                let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
                file.write_all(more).unwrap();
            };
            let Opened::Large(file) = open(&path).unwrap() else {
                panic!()
            };
            let grown = |followed| match followed {
                Followed::Grown {
                    file,
                    page,
                    restarted,
                } => (file, page, restarted),
                _ => panic!("nothing new"),
            };

            // Jumping to the end shows whole lines and leaves room to grow.
            let from = file.follow_from(0, PAGE_BYTES, true);
            let (file, page, restarted) = grown(follow(&path, &from).unwrap());
            let page = page.unwrap();
            assert!(!restarted && page.end == file.len());
            assert!(page.text.starts_with("log line €\n") && page.text.ends_with("€\n"));
            assert!(page.end - page.start <= PAGE_BYTES / 2);
            let from = file.follow_from(page.start, page.end, true);
            assert!(matches!(follow(&path, &from).unwrap(), Followed::Unchanged));

            // A character that arrives byte by byte appears once it is complete.
            let smile = bytes("😀");
            for at in 0..smile.len() - 1 {
                append(&smile[at..at + 1]);
                assert!(matches!(follow(&path, &from).unwrap(), Followed::Unchanged));
            }
            append(&smile[smile.len() - 1..]);
            let (file, next, _) = grown(follow(&path, &from).unwrap());
            let next = next.unwrap();
            assert_eq!(next.start, page.start);
            assert_eq!(next.text, format!("{}😀", page.text));

            // A view elsewhere only learns the new size.
            let from = file.follow_from(0, PAGE_BYTES, false);
            append(&bytes("\n"));
            let (file, page, _) = grown(follow(&path, &from).unwrap());
            assert!(page.is_none());

            // The page moves on when it is full.
            append(&bytes("more\n").repeat(60_000));
            let from = file.follow_from(next.start, file.len(), true);
            let (file, page, _) = grown(follow(&path, &from).unwrap());
            let page = page.unwrap();
            assert!(page.start > next.start && page.end == file.len());

            // Another file in its place, even a longer one, starts over.
            for text in ["fresh é\n", &"another log\n".repeat(750_000)] {
                let paused = file.follow_from(page.start, page.end, false);
                let from = file.follow_from(page.start, page.end, true);
                fs::rename(&path, dir.path().join("app.1.log")).unwrap();
                assert!(follow(&path, &from).is_err());
                let mut new = bom.to_vec();
                new.extend(bytes(text));
                fs::write(&path, new).unwrap();
                assert!(matches!(
                    follow(&path, &paused).unwrap(),
                    Followed::Restarted
                ));
                let (file, page, restarted) = grown(follow(&path, &from).unwrap());
                let page = page.unwrap();
                assert!(restarted && page.end == file.len());
                assert!(text.ends_with(&page.text) && !page.text.is_empty());
            }

            // Emptied in place.
            fs::write(&path, "").unwrap();
            let (file, page, restarted) = grown(follow(&path, &from).unwrap());
            assert!(restarted && file.len() == 0 && page.unwrap().text.is_empty());
        }
    }

    fn paged(bytes: &[u8]) -> (tempfile::TempDir, LargeFile) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paged.txt");
        fs::write(&path, bytes).unwrap();
        match open_paged(&path, None, || false, |_, _| {}).unwrap() {
            Opened::Large(file) => (dir, file),
            Opened::Text { .. } => panic!("not paged"),
        }
    }

    #[test]
    fn bl075_an_unpaired_surrogate_does_not_hide_the_page() {
        let mut bytes = vec![0xFF, 0xFE];
        for word in [b'a' as u16, 0xD800, b'b' as u16, b'\n' as u16] {
            bytes.extend(word.to_le_bytes());
        }
        let (_dir, mut file) = paged(&bytes);
        let page = file.page(0).unwrap();
        assert_eq!(page.text, "a\u{FFFD}b\n");
        assert!(!page.had_invalid_utf8);
        let options = search_opts(true, false);
        let found = file
            .find_with_progress("b$", 0, options, || false, |_, _| {})
            .unwrap();
        assert_eq!(found, Some((6, 2)));
    }

    #[test]
    fn bl110_regex_matches_are_paired_across_chunks() {
        // An odd number of quotes in the text that a chunk repeats would pair up the wrong ones.
        let line = "\"key\": \"some value\", 12\n";
        let count = 2 * 1024 * 1024 / line.len() + 7;
        let (_dir, mut file) = paged(line.repeat(count).as_bytes());
        let all = file
            .find_all_with_progress(
                "\"[^\"]*\"",
                search_opts(true, false),
                10,
                || false,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(all.total, 2 * count);
    }

    #[test]
    fn bl074_the_missing_line_ending_is_looked_for_once() {
        let text = "ab\r\n".repeat(300_000);
        let (_dir, mut file) = paged(text.as_bytes());
        let started = std::time::Instant::now();
        let all = file
            .find_all_with_progress("ab\n", search_opts(false, false), 10, || false, |_, _| {})
            .unwrap();
        assert_eq!(all.total, 300_000);
        // It took minutes.
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }
}
