//! The command table: the one place that says what a command is called in the menus and the
//! palette, and which keys run it. `App::build_menu` lays out the menus.

use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;

use Scope::*;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    New = 101,
    Open,
    Save,
    SaveAs,
    CloseTab,
    CloseOtherTabs,
    CloseTabsRight,
    ReopenClosedTab,
    ToggleRestoreSession,
    CopyPath,
    RevealInExplorer,
    Exit,
    NewWindow,
    Detach,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    Delete,
    SelectAll,
    PreviewCopy,
    PreviewSelectAll,
    DuplicateLine,
    DeleteLine,
    InsertLineBelow,
    InsertLineAbove,
    SelectLine,
    IndentLines,
    OutdentLines,
    MoveLineUp,
    MoveLineDown,
    ToggleComment,
    SortLinesAsc,
    SortLinesDesc,
    SortLinesNaturalAsc,
    SortLinesNaturalDesc,
    ReverseLines,
    RemoveEmptyLines,
    DeduplicateLines,
    TrimTrailingWhitespace,
    ToUppercase,
    ToLowercase,
    Find,
    FindAll,
    FindAllTabs,
    FindInFolder,
    FilterLines,
    FilterLinesInvert,
    Replace,
    NextMatch,
    PrevMatch,
    FindNextFromSelection,
    FindPrevFromSelection,
    ToggleRegex,
    ToggleWholeWord,
    ToggleInSelection,
    ToggleMultiline,
    GoTo,
    DocumentOutline,
    NavigateBack,
    NavigateForward,
    GoToLastEdit,
    TogglePinTab,
    CommandPalette,
    QuickSwitchTab,
    Format,
    MinifyJson,
    IndentSpaces2,
    IndentSpaces4,
    IndentTabs,
    FormatOnSave,
    Wrap,
    ToggleLineNumbers,
    ToggleSyntax,
    ToggleWhitespace,
    ToggleHighlightCurrentLine,
    ToggleDistractionFree,
    JumpMatchingBracket,
    ToggleAlwaysOnTop,
    ThemeSystem,
    ThemeLight,
    ThemeDark,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    NextPage,
    PrevPage,
    FollowFile,
    CheckUpdates,
    InstallUpdate,
    ChannelStable,
    ChannelPreview,
    About,
    Reload,
    ConflictReload,
    ConflictSaveCopy,
    ConflictKeep,
    RegisterFileTypes,
    OpenDefaultApps,
    ToggleContextMenu,
    UnregisterFileTypes,
    AddNextOccurrence,
    AddCursorAbove,
    AddCursorBelow,
    SkipOccurrence,
    SelectAllOccurrences,
    RemoveLastCursor,
    ToggleMarkdownPreview,
    SplitEditor,
    SplitWithTab,
    CompareWithTab,
    NextDiff,
    PrevDiff,
    ToggleCompareIgnoreWhitespace,
    CloseSplit,
    ValidateDocument,
    ToggleLiveDiagnostics,
    DocumentInfo,
    WordCount,
    InsertDateTime,
    ExternalReload,
    ExternalKeep,
    StripAnsi,
    Base64Encode,
    Base64Decode,
    UrlEncode,
    UrlDecode,
    JsonToYaml,
    YamlToJson,
    PeekTimestamp,
    PeekJwt,
    Preferences,
}

/// Where the keys of a command work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Anywhere,
    /// Not in the search boxes, which edit their own text.
    OutsideInputs,
    /// Not in the search panel.
    OutsidePanel,
    /// In the Markdown preview.
    Preview,
    /// In a tab of the paged viewer.
    Paged,
    /// In any other tab.
    NotPaged,
    /// In an editor with one cursor.
    OneCursor,
    /// In an editor with one selection that spans lines.
    SelectedLines,
    /// Windows or the text control handles the key; it is only shown.
    Native,
}

/// A key press. `chord` means that Ctrl+K came first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub chord: bool,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub vk: u16,
}

pub struct Command {
    pub action: Action,
    /// The label in the menus, empty if the command is in none.
    pub menu: &'static str,
    /// The label in the palette, empty if the command is left out.
    pub palette: &'static str,
    /// The shortcut as shown, empty if there is none.
    pub shortcut: &'static str,
    key: Option<Key>,
    /// More keys that do the same, which are not shown.
    also: &'static [Key],
    pub scope: Scope,
}

impl Command {
    const fn on(mut self, shortcut: &'static str, scope: Scope) -> Self {
        self.shortcut = shortcut;
        self.key = Some(key(shortcut));
        self.scope = scope;
        self
    }

    const fn also(mut self, keys: &'static [Key]) -> Self {
        self.also = keys;
        self
    }

    pub fn keys(&self) -> impl Iterator<Item = Key> {
        self.key.into_iter().chain(self.also.iter().copied())
    }

    /// `label` as a menu shows it, with the shortcut on the right.
    pub fn menu_text(&self, label: &str) -> String {
        if self.shortcut.is_empty() {
            label.to_owned()
        } else {
            format!("{label}\t{}", self.shortcut)
        }
    }
}

const fn command(action: Action, menu: &'static str, palette: &'static str) -> Command {
    Command {
        action,
        menu,
        palette,
        shortcut: "",
        key: None,
        also: &[],
        scope: Anywhere,
    }
}

/// Reads a shortcut as it is shown. An unknown key does not compile.
const fn key(shortcut: &str) -> Key {
    let mut key = Key {
        chord: false,
        ctrl: false,
        shift: false,
        alt: false,
        vk: 0,
    };
    let mut rest = shortcut.as_bytes();
    loop {
        rest = match rest {
            [b'C', b't', b'r', b'l', b'+', b'K', b' ', rest @ ..] => {
                key.chord = true;
                rest
            }
            [b'C', b't', b'r', b'l', b'+', rest @ ..] => {
                key.ctrl = true;
                rest
            }
            [b'S', b'h', b'i', b'f', b't', b'+', rest @ ..] => {
                key.shift = true;
                rest
            }
            [b'A', b'l', b't', b'+', rest @ ..] => {
                key.alt = true;
                rest
            }
            _ => break,
        };
    }
    key.vk = match rest {
        // The codes of letters and digits are their ASCII codes.
        [c @ (b'A'..=b'Z' | b'0'..=b'9')] => *c as u16,
        [b'F', n @ b'1'..=b'9'] => VK_F1 + (*n - b'1') as u16,
        b"F11" => VK_F11,
        b"+" => VK_OEM_PLUS,
        b"-" => VK_OEM_MINUS,
        b"," => VK_OEM_COMMA,
        b"/" => VK_OEM_2,
        b"\\" => VK_OEM_5,
        b"Num+" => VK_ADD,
        b"Num-" => VK_SUBTRACT,
        b"Num0" => VK_NUMPAD0,
        b"Up" => VK_UP,
        b"Down" => VK_DOWN,
        b"Left" => VK_LEFT,
        b"Right" => VK_RIGHT,
        b"Tab" => VK_TAB,
        b"Enter" => VK_RETURN,
        b"Backspace" => VK_BACK,
        b"Del" => VK_DELETE,
        b"Insert" => VK_INSERT,
        _ => panic!("unknown key"),
    };
    key
}

/// The command that `key` runs, the first in the table if there are several.
pub fn for_key(key: Key, mut in_scope: impl FnMut(Scope) -> bool) -> Option<Action> {
    COMMANDS
        .iter()
        .find(|command| command.keys().any(|k| k == key) && in_scope(command.scope))
        .map(|command| command.action)
}

/// What the status bar says while a chord waits for its second key.
pub const CHORD_HINT: &str =
    "Ctrl+K … waiting for the next key (Ctrl+D: skip occurrence · V: Markdown preview)";

impl Action {
    pub fn from_id(id: u32) -> Option<Self> {
        COMMANDS
            .iter()
            .map(|command| command.action)
            .find(|action| *action as u32 == id)
    }

    pub fn command(self) -> &'static Command {
        COMMANDS
            .iter()
            .find(|command| command.action == self)
            .expect("every action is in the table")
    }
}

/// Every action once, in the order of the palette.
pub static COMMANDS: &[Command] = &{
    use Action::*;
    [
        command(New, "New tab", "File: New Tab").on("Ctrl+N", Anywhere),
        command(NewWindow, "New window", "File: New Window").on("Ctrl+Shift+N", Anywhere),
        command(Open, "Open…", "File: Open…").on("Ctrl+O", Anywhere),
        command(Save, "Save", "File: Save").on("Ctrl+S", Anywhere),
        command(SaveAs, "Save as…", "File: Save As…").on("Ctrl+Shift+S", Anywhere),
        command(Reload, "Reload from disk", "File: Reload from Disk").on("F5", Anywhere),
        command(CloseTab, "Close tab", "File: Close Tab").on("Ctrl+W", Anywhere),
        command(CloseOtherTabs, "Close other tabs", "Tabs: Close Other Tabs"),
        command(
            CloseTabsRight,
            "Close tabs to the right",
            "Tabs: Close Tabs to the Right",
        ),
        command(
            ReopenClosedTab,
            "Reopen closed tab",
            "File: Reopen Closed Tab",
        )
        .on("Ctrl+Shift+T", Anywhere),
        command(
            ToggleRestoreSession,
            "Remember session && drafts",
            "File: Toggle Remember Session & Drafts",
        ),
        command(Preferences, "Preferences…", "File: Preferences…").on("Ctrl+,", Anywhere),
        command(CopyPath, "Copy file path", "File: Copy Path"),
        command(
            RevealInExplorer,
            "Reveal in Explorer",
            "File: Reveal in Explorer",
        ),
        command(DocumentInfo, "Document info…", "File: Document Info…"),
        command(ConflictReload, "Conflict: &Reload from disk", ""),
        command(ConflictSaveCopy, "Conflict: &Save a Copy…", ""),
        command(ConflictKeep, "Conflict: &Keep Editing", ""),
        command(ExternalReload, "External change: &Reload", ""),
        command(ExternalKeep, "External change: &Keep Current", ""),
        command(RegisterFileTypes, "Register supported file types", ""),
        command(OpenDefaultApps, "Open Windows Default Apps…", ""),
        command(
            ToggleContextMenu,
            "Add \"Open with Lightpad\" to right-click menu",
            "",
        ),
        command(UnregisterFileTypes, "Remove file type registration", ""),
        command(Exit, "Exit", "").on("Alt+F4", Native),
        command(Undo, "Undo", "Edit: Undo")
            .on("Ctrl+Z", OutsideInputs)
            .also(&[key("Alt+Backspace")]),
        command(Redo, "Redo", "Edit: Redo")
            .on("Ctrl+Y", OutsideInputs)
            .also(&[key("Ctrl+Shift+Z")]),
        command(Cut, "Cut", "Edit: Cut").on("Ctrl+X", Native),
        command(PreviewCopy, "Copy", "")
            .on("Ctrl+C", Preview)
            .also(&[key("Ctrl+Insert")]),
        command(Copy, "Copy", "Edit: Copy")
            .on("Ctrl+C", OutsideInputs)
            .also(&[key("Ctrl+Insert")]),
        command(Paste, "Paste", "Edit: Paste").on("Ctrl+V", OutsideInputs),
        command(Delete, "Delete", "").on("Del", Native),
        command(SelectAll, "Select all", "Edit: Select All").on("Ctrl+A", Native),
        command(PreviewSelectAll, "Select all", "").on("Ctrl+A", Native),
        command(
            DuplicateLine,
            "Duplicate line / selection",
            "Edit: Duplicate Line / Selection",
        )
        .on("Shift+Alt+Down", OutsideInputs),
        command(DeleteLine, "Delete line", "Edit: Delete Line").on("Ctrl+Shift+K", OutsideInputs),
        command(
            InsertLineBelow,
            "Insert line below",
            "Edit: Insert Line Below",
        )
        .on("Ctrl+Enter", OutsidePanel),
        command(
            InsertLineAbove,
            "Insert line above",
            "Edit: Insert Line Above",
        )
        .on("Ctrl+Shift+Enter", OutsidePanel),
        command(
            SelectLine,
            "Select / expand line",
            "Edit: Select / Expand Line",
        )
        .on("Ctrl+L", OutsideInputs),
        command(IndentLines, "Indent lines", "Edit: Indent Lines").on("Tab", SelectedLines),
        command(OutdentLines, "Outdent lines", "Edit: Outdent Lines").on("Shift+Tab", OneCursor),
        command(MoveLineUp, "Move line up", "Edit: Move Line Up").on("Alt+Up", OutsideInputs),
        command(MoveLineDown, "Move line down", "Edit: Move Line Down")
            .on("Alt+Down", OutsideInputs),
        command(ToggleComment, "Toggle comment", "Edit: Toggle Comment")
            .on("Ctrl+/", OutsideInputs),
        command(
            SortLinesAsc,
            "Sort lines (A → Z)",
            "Edit: Sort Lines (A → Z)",
        ),
        command(
            SortLinesDesc,
            "Sort lines (Z → A)",
            "Edit: Sort Lines (Z → A)",
        ),
        command(
            SortLinesNaturalAsc,
            "Sort lines naturally (1 → 10)",
            "Edit: Sort Lines Naturally (1 → 10)",
        ),
        command(
            SortLinesNaturalDesc,
            "Sort lines naturally (10 → 1)",
            "Edit: Sort Lines Naturally (10 → 1)",
        ),
        command(
            ReverseLines,
            "Reverse line order",
            "Edit: Reverse Line Order",
        ),
        command(
            RemoveEmptyLines,
            "Remove empty lines",
            "Edit: Remove Empty Lines",
        ),
        command(
            DeduplicateLines,
            "Remove duplicate lines",
            "Edit: Remove Duplicate Lines",
        ),
        command(
            TrimTrailingWhitespace,
            "Trim trailing whitespace",
            "Edit: Trim Trailing Whitespace",
        ),
        command(ToUppercase, "UPPERCASE", "Edit: UPPERCASE"),
        command(ToLowercase, "lowercase", "Edit: lowercase"),
        command(StripAnsi, "", "Edit: Strip ANSI Escape Codes"),
        command(Base64Encode, "", "Edit: Base64 Encode"),
        command(Base64Decode, "", "Edit: Base64 Decode"),
        command(UrlEncode, "", "Edit: URL Encode (Percent-Encode)"),
        command(UrlDecode, "", "Edit: URL Decode (Percent-Decode)"),
        command(PeekTimestamp, "", "Edit: Peek Unix Timestamp…"),
        command(PeekJwt, "", "Edit: Peek JWT Token…"),
        command(
            AddNextOccurrence,
            "Add next occurrence",
            "Edit: Add Next Occurrence",
        )
        .on("Ctrl+D", OutsideInputs),
        command(AddCursorAbove, "Add cursor above", "Edit: Add Cursor Above")
            .on("Ctrl+Alt+Up", OutsideInputs),
        command(AddCursorBelow, "Add cursor below", "Edit: Add Cursor Below")
            .on("Ctrl+Alt+Down", OutsideInputs),
        command(
            SelectAllOccurrences,
            "Select all occurrences",
            "Edit: Select All Occurrences",
        )
        .on("Ctrl+Shift+L", OutsideInputs),
        command(SkipOccurrence, "Skip to next occurrence", "").on("Ctrl+K Ctrl+D", Anywhere),
        command(
            RemoveLastCursor,
            "Remove last cursor",
            "Edit: Remove Last Cursor",
        )
        .on("Ctrl+U", OutsideInputs),
        command(InsertDateTime, "Insert date/time", "Edit: Insert Date/Time")
            .on("Ctrl+Shift+D", OutsideInputs),
        command(WordCount, "Word count…", "Edit: Word Count…"),
        command(Find, "Find…", "Search: Find…").on("Ctrl+F", Anywhere),
        command(FindAll, "Find all…", "Search: Find All…").on("Ctrl+Shift+F", Anywhere),
        command(
            FindAllTabs,
            "Find in all open tabs…",
            "Search: Find in All Open Tabs…",
        )
        .on("Ctrl+Alt+F", Anywhere),
        command(FindInFolder, "Find in folder…", "Search: Find in Folder…")
            .on("Ctrl+Shift+H", Anywhere),
        command(
            FilterLines,
            "Filter lines (Grep view)…",
            "Search: Filter Lines (Grep View)…",
        )
        .on("Ctrl+Shift+G", Anywhere),
        command(
            FilterLinesInvert,
            "Filter lines — exclude matching…",
            "Search: Filter Lines (Exclude Matching)…",
        ),
        command(Replace, "Replace…", "Search: Replace…").on("Ctrl+H", Anywhere),
        command(NextMatch, "Find next", "").on("F3", Anywhere),
        command(PrevMatch, "Find previous", "").on("Shift+F3", Anywhere),
        command(
            FindNextFromSelection,
            "Find next from selection",
            "Search: Find Next from Selection",
        )
        .on("Ctrl+F3", Anywhere),
        command(FindPrevFromSelection, "Find previous from selection", "")
            .on("Ctrl+Shift+F3", Anywhere),
        command(
            ToggleWholeWord,
            "Match whole word (\\b)",
            "Search: Toggle Whole Word (\\b)",
        ),
        command(
            ToggleInSelection,
            "Find in selection",
            "Search: Toggle Find in Selection",
        )
        .on("Alt+L", Anywhere),
        command(
            ToggleRegex,
            "Use regular expression (.*)",
            "Search: Toggle Regular Expression",
        ),
        command(
            ToggleMultiline,
            "Multi-line / Block search",
            "Search: Toggle Multi-Line Search",
        ),
        command(GoTo, "Go to line…", "Search: Go to Line / Column…").on("Ctrl+G", Anywhere),
        command(
            DocumentOutline,
            "Document outline…",
            "Search: Document Outline…",
        )
        .on("Ctrl+Shift+O", Anywhere),
        command(NavigateBack, "Navigate back", "Search: Navigate Back").on("Alt+Left", NotPaged),
        command(
            NavigateForward,
            "Navigate forward",
            "Search: Navigate Forward",
        )
        .on("Alt+Right", NotPaged),
        command(GoToLastEdit, "Go to last edit", "Search: Go to Last Edit")
            .on("Ctrl+Shift+Backspace", OutsideInputs),
        command(
            JumpMatchingBracket,
            "Jump to matching bracket",
            "Search: Jump to Matching Bracket",
        )
        .on("Ctrl+Shift+\\", OutsideInputs),
        command(Format, "Format document", "Format: Format Document").on("Alt+Shift+F", Anywhere),
        command(MinifyJson, "Minify JSON", "Format: Minify JSON"),
        command(JsonToYaml, "", "Format: Convert JSON to YAML"),
        command(YamlToJson, "", "Format: Convert YAML to JSON"),
        command(
            ValidateDocument,
            "Validate syntax",
            "Format: Validate Syntax",
        ),
        command(
            ToggleLiveDiagnostics,
            "Live syntax diagnostics",
            "Format: Toggle Live Syntax Diagnostics",
        ),
        command(IndentSpaces2, "Indent: 2 spaces", "Format: Indent 2 Spaces"),
        command(IndentSpaces4, "Indent: 4 spaces", "Format: Indent 4 Spaces"),
        command(IndentTabs, "Indent: Tabs", "Format: Indent Tabs"),
        command(
            FormatOnSave,
            "Format on save",
            "Format: Toggle Format on Save",
        ),
        command(Wrap, "Word wrap", "View: Toggle Word Wrap"),
        command(
            ToggleLineNumbers,
            "Line numbers",
            "View: Toggle Line Numbers",
        ),
        command(
            ToggleSyntax,
            "Syntax highlighting",
            "View: Toggle Syntax Highlighting",
        ),
        command(
            ToggleWhitespace,
            "Show whitespace",
            "View: Toggle Whitespace Markers",
        ),
        command(
            ToggleHighlightCurrentLine,
            "Highlight current line",
            "View: Toggle Highlight Current Line",
        ),
        command(
            ToggleDistractionFree,
            "Distraction-free mode",
            "View: Toggle Distraction-Free Mode",
        )
        .on("F11", Anywhere),
        command(
            ToggleMarkdownPreview,
            "Markdown preview (side by side)",
            "View: Toggle Markdown Preview",
        )
        .on("Ctrl+K V", Anywhere)
        .also(&[key("Ctrl+K Ctrl+V")]),
        command(
            SplitEditor,
            "Split editor",
            "View: Split Editor (Same Document)",
        )
        .on("Ctrl+\\", OutsideInputs),
        command(
            SplitWithTab,
            "Split with tab…",
            "View: Split Editor With Tab…",
        ),
        command(
            CompareWithTab,
            "Compare two tabs…",
            "View: Compare Two Open Tabs…",
        ),
        command(NextDiff, "Next difference", "View: Next Difference").on("F7", Anywhere),
        command(PrevDiff, "Previous difference", "View: Previous Difference")
            .on("Shift+F7", Anywhere),
        command(
            ToggleCompareIgnoreWhitespace,
            "Ignore whitespace in compare",
            "View: Toggle Compare Ignore Whitespace",
        ),
        command(
            CloseSplit,
            "Close split / compare view",
            "View: Close Split / Compare View",
        ),
        command(FollowFile, "Follow end of file", "View: Follow End of File"),
        command(PrevPage, "Previous page", "").on("Alt+Left", Paged),
        command(NextPage, "Next page", "").on("Alt+Right", Paged),
        command(
            ToggleAlwaysOnTop,
            "Always on top",
            "View: Toggle Always on Top",
        ),
        command(
            ThemeSystem,
            "Follow Windows theme",
            "View: Theme — Follow Windows",
        ),
        command(
            ThemeLight,
            "Light (Warm Paper)",
            "View: Theme — Light (Warm Paper)",
        ),
        command(
            ThemeDark,
            "Dark (Charcoal)",
            "View: Theme — Dark (Charcoal)",
        ),
        command(ZoomIn, "Zoom in", "View: Zoom In")
            .on("Ctrl++", Anywhere)
            .also(&[
                key("Ctrl+Shift++"),
                key("Ctrl+Num+"),
                key("Ctrl+Shift+Num+"),
            ]),
        command(ZoomOut, "Zoom out", "View: Zoom Out")
            .on("Ctrl+-", Anywhere)
            .also(&[
                key("Ctrl+Shift+-"),
                key("Ctrl+Num-"),
                key("Ctrl+Shift+Num-"),
            ]),
        command(ZoomReset, "Reset zoom", "View: Reset Zoom")
            .on("Ctrl+0", Anywhere)
            .also(&[
                key("Ctrl+Shift+0"),
                key("Ctrl+Num0"),
                key("Ctrl+Shift+Num0"),
            ]),
        command(
            QuickSwitchTab,
            "Quick switch tab…",
            "Tabs: Quick Switch Tab…",
        )
        .on("Ctrl+P", Anywhere),
        command(CommandPalette, "Command palette…", "").on("Ctrl+Shift+P", Anywhere),
        command(TogglePinTab, "Pin tab", "Tabs: Pin / Unpin Tab"),
        command(Detach, "Detach tab", "Tabs: Detach Tab"),
        command(
            InstallUpdate,
            "Install update…",
            "Help: Install / Restart Update…",
        ),
        command(
            CheckUpdates,
            "Check for updates…",
            "Help: Check for Updates…",
        ),
        command(ChannelStable, "Update channel: Stable", ""),
        command(ChannelPreview, "Update channel: Preview", ""),
        command(About, "About Lightpad", "Help: About Lightpad"),
    ]
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_action_is_in_the_table_once() {
        let mut ids: Vec<u32> = COMMANDS.iter().map(|c| c.action as u32).collect();
        ids.sort_unstable();
        assert!(
            ids.into_iter()
                .eq(Action::New as u32..=Action::Preferences as u32)
        );
        for command in COMMANDS {
            assert!(!command.menu.is_empty() || !command.palette.is_empty());
        }
    }

    #[test]
    fn no_two_commands_share_a_key_in_the_same_place() {
        for (at, first) in COMMANDS.iter().enumerate() {
            for second in &COMMANDS[at + 1..] {
                let shared = first.keys().any(|a| second.keys().any(|b| a == b));
                let apart = matches!(
                    (first.scope, second.scope),
                    // The preview comes first in the table, so it wins there.
                    (NotPaged, Paged) | (Preview, OutsideInputs) | (Native, Native)
                );
                assert!(
                    !shared || apart,
                    "{:?} and {:?}",
                    first.action,
                    second.action
                );
            }
        }
    }

    #[test]
    fn chords_work_anywhere_and_are_in_the_hint() {
        for command in COMMANDS {
            if let Some(second) = command.shortcut.strip_prefix("Ctrl+K ") {
                assert_eq!(command.scope, Anywhere);
                assert!(CHORD_HINT.contains(&format!("{second}: ")), "{second}");
            }
        }
    }

    #[test]
    fn shortcuts_are_read_as_they_are_shown() {
        let pressed = |chord, ctrl, shift, alt, vk| Key {
            chord,
            ctrl,
            shift,
            alt,
            vk,
        };
        assert_eq!(
            key("Ctrl++"),
            pressed(false, true, false, false, VK_OEM_PLUS)
        );
        assert_eq!(key("Alt+Shift+F"), pressed(false, false, true, true, VK_F));
        assert_eq!(key("Shift+F7"), pressed(false, false, true, false, VK_F7));
        assert_eq!(
            key("Ctrl+K Ctrl+D"),
            pressed(true, true, false, false, VK_D)
        );
    }

    #[test]
    fn palette_labels_have_category_prefixes_and_no_menu_escapes() {
        const PREFIXES: &[&str] = &[
            "File: ", "Edit: ", "Search: ", "Format: ", "View: ", "Tabs: ", "Help: ",
        ];
        for command in COMMANDS {
            if command.palette.is_empty() {
                continue;
            }
            assert!(
                !command.palette.contains("&&"),
                "palette label for {:?} contains Win32 menu escape &&: {}",
                command.action,
                command.palette
            );
            assert!(
                PREFIXES.iter().any(|p| command.palette.starts_with(p)),
                "palette label for {:?} missing category prefix: {}",
                command.action,
                command.palette
            );
        }
        // Key navigation commands are present in both menus and palette.
        for action in [
            Action::DocumentOutline,
            Action::NavigateBack,
            Action::NavigateForward,
            Action::GoToLastEdit,
            Action::JumpMatchingBracket,
            Action::CloseOtherTabs,
            Action::CloseTabsRight,
        ] {
            let cmd = action.command();
            assert!(!cmd.menu.is_empty(), "{action:?} missing menu label");
            assert!(!cmd.palette.is_empty(), "{action:?} missing palette label");
        }
    }

    #[test]
    fn bl160_palette_transforms_are_zero_chrome_and_unambiguous() {
        for action in [
            Action::StripAnsi,
            Action::Base64Encode,
            Action::Base64Decode,
            Action::UrlEncode,
            Action::UrlDecode,
            Action::JsonToYaml,
            Action::YamlToJson,
            Action::PeekTimestamp,
            Action::PeekJwt,
        ] {
            let cmd = action.command();
            assert!(
                cmd.menu.is_empty(),
                "{action:?} should stay out of top menus (zero-chrome)"
            );
            assert!(
                !cmd.palette.is_empty(),
                "{action:?} must have a Command Palette label"
            );
            assert!(
                cmd.shortcut.is_empty(),
                "{action:?} should not claim a global shortcut"
            );
        }
    }
}
