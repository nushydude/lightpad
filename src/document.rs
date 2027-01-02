//! File decoding, newline preservation, and bounded read-only access to large files.
//!
//! Editable files are limited to 8 MiB. Large-file offsets refer to bytes in the
//! original file (including any BOM); pages contain at most 256 KiB of source data.
//! Every encoding that can be edited can also be paged.

mod codec;
mod io;
mod large;
#[cfg(test)]
mod tests;

use std::{
    fs::{self, File},
    io as std_io,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub use codec::{OpenEncodingHint, count_unrepresentable_chars, probe_open_failure};
#[cfg(test)]
pub use io::open;
pub use io::{follow, open_paged, open_with_encoding, open_with_preferred_encoding, save};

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

    pub const fn default_extension(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Jsonc => "jsonc",
            Self::Xml => "xml",
            Self::Html => "html",
            Self::Css => "css",
            Self::JavaScript => "js",
            Self::TypeScript => "ts",
            Self::Markdown => "md",
            Self::Rust => "rs",
            Self::Python => "py",
            Self::Toml => "toml",
            Self::Yaml => "yaml",
            Self::Shell => "sh",
            Self::Sql => "sql",
            Self::Plain => "txt",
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

    pub(crate) const fn is_utf16(self) -> bool {
        matches!(self, Self::Utf16Le | Self::Utf16Be)
    }

    pub(crate) const fn is_utf8(self) -> bool {
        matches!(self, Self::Utf8 | Self::Utf8Bom)
    }

    pub(super) const fn bom_bytes(self) -> &'static [u8] {
        match self {
            Self::Utf8Bom => &[0xef, 0xbb, 0xbf],
            Self::Utf16Le => &[0xff, 0xfe],
            Self::Utf16Be => &[0xfe, 0xff],
            Self::Utf8 | Self::Windows1252 | Self::Latin1 => &[],
        }
    }

    pub(super) const fn decode_u16(self, bytes: [u8; 2]) -> u16 {
        match self {
            Self::Utf16Le => u16::from_le_bytes(bytes),
            _ => u16::from_be_bytes(bytes),
        }
    }

    pub(super) const fn encode_u16(self, word: u16) -> [u8; 2] {
        match self {
            Self::Utf16Le => word.to_le_bytes(),
            _ => word.to_be_bytes(),
        }
    }

    pub(super) fn decode_single_byte(self, b: u8) -> char {
        match self {
            Self::Windows1252 => codec::decode_windows1252_byte(b),
            _ => b as char,
        }
    }

    pub(super) fn encode_single_byte(self, ch: char) -> Option<u8> {
        match self {
            Self::Windows1252 => codec::encode_windows1252_char(ch),
            Self::Latin1 => u8::try_from(ch as u32).ok(),
            _ => None,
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
    #[cfg(test)]
    pub const fn new(encoding: Encoding, eol: Eol) -> Self {
        Self {
            encoding,
            eol,
            mixed_eol: false,
            no_bom: false,
            altered_on_load: false,
        }
    }

    pub const fn encoding(self) -> Encoding {
        self.encoding
    }

    pub const fn eol(self) -> Eol {
        self.eol
    }

    pub const fn with_encoding(self, encoding: Encoding) -> Self {
        Self {
            encoding,
            no_bom: self.no_bom && self.encoding.is_utf16() && encoding.is_utf16(),
            ..self
        }
    }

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
            no_bom: self.no_bom && self.encoding.is_utf16(),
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextStats {
    pub words: usize,
    pub chars: usize,
    pub utf16_units: usize,
    pub lines: usize,
    pub non_whitespace_chars: usize,
}

/// Computes word, character, UTF-16 code-unit, and line counts in a single zero-allocation pass.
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

    pub fn read(path: &Path) -> std_io::Result<Self> {
        Ok(Self::from_metadata(&fs::metadata(path)?))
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

    pub(super) fn from_metadata(metadata: &fs::Metadata) -> Self {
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
    pub byte_len: usize,
    pub utf16_len: usize,
    pub snippet: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LargeSearchAll {
    pub matches: Vec<LargeMatch>,
    pub total: usize,
    pub truncated: bool,
}

pub(super) fn invalid(message: &str) -> std_io::Error {
    std_io::Error::new(std_io::ErrorKind::InvalidData, message)
}

pub(super) fn interrupted(message: &str) -> std_io::Error {
    std_io::Error::new(std_io::ErrorKind::Interrupted, message)
}
