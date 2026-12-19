//! Normalized keystrokes, declarative chord matching, shared scroll decoding,
//! and IME composition checks for key routing across the workspace.
use gpui_kit::{
    App, Keystroke, Window,
    component::{WindowExt as _, input::AnyInputState},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyCode {
    Char(char),
    Escape,
    Enter,
    Tab,
    Backspace,
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    F8,
    F9,
    F10,
    F12,
    Other,
}

/// Normalized key representation decoupled from platform `key_char` quirks.
///
/// For `KeyCode::Char(c)`, ASCII letter case encodes Shift so both live typing
/// (`key_char: Some("G")`) and synthetic replay (`key: "g", shift: true`) match
/// the same `Key::plain('G')`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    pub code: KeyCode,
    pub ctrl: bool,
    pub alt: bool,
    pub platform: bool,
    pub shift: bool,
}

impl Key {
    pub(crate) const fn plain(ch: char) -> Self {
        Self {
            code: KeyCode::Char(ch),
            ctrl: false,
            alt: false,
            platform: false,
            shift: false,
        }
    }

    pub(crate) fn from_keystroke(k: &Keystroke) -> Self {
        let ctrl = k.modifiers.control;
        let alt = k.modifiers.alt;
        let platform = k.modifiers.platform;
        let shift = k.modifiers.shift;

        let named = match k.key.as_str() {
            "escape" => Some(KeyCode::Escape),
            "enter" => Some(KeyCode::Enter),
            "tab" => Some(KeyCode::Tab),
            "backspace" => Some(KeyCode::Backspace),
            "up" => Some(KeyCode::Up),
            "down" => Some(KeyCode::Down),
            "left" => Some(KeyCode::Left),
            "right" => Some(KeyCode::Right),
            "pageup" => Some(KeyCode::PageUp),
            "pagedown" => Some(KeyCode::PageDown),
            "home" => Some(KeyCode::Home),
            "end" => Some(KeyCode::End),
            "f8" => Some(KeyCode::F8),
            "f9" => Some(KeyCode::F9),
            "f10" => Some(KeyCode::F10),
            "f12" => Some(KeyCode::F12),
            _ => None,
        };
        if let Some(code) = named {
            return Self {
                code,
                ctrl,
                alt,
                platform,
                shift,
            };
        }

        // With control/alt/platform held, match on the base key rather than a
        // control-character `key_char` (e.g. `\x03` for Ctrl-C).
        if ctrl || alt || platform {
            let mut chars = k.key.chars();
            if let (Some(ch), None) = (chars.next(), chars.next()) {
                return Self {
                    code: KeyCode::Char(ch.to_ascii_lowercase()),
                    ctrl,
                    alt,
                    platform,
                    shift,
                };
            }
            return Self {
                code: KeyCode::Other,
                ctrl,
                alt,
                platform,
                shift,
            };
        }

        // Plain / shifted printable character.
        if let Some(ch) = k.key_char.as_deref().and_then(single_char) {
            return Self::plain(ch);
        }
        match k.key.as_str() {
            "space" => return Self::plain(' '),
            "backslash" => return Self::plain('\\'),
            _ => {}
        }
        if let Some(ch) = single_char(&k.key) {
            let ch = if shift && ch.is_ascii_alphabetic() {
                ch.to_ascii_uppercase()
            } else {
                ch
            };
            return Self::plain(ch);
        }
        Self {
            code: KeyCode::Other,
            ctrl,
            alt,
            platform,
            shift,
        }
    }

    pub(crate) const fn is_plain(&self) -> bool {
        !self.ctrl && !self.alt && !self.platform
    }

    pub(crate) const fn is_escape(&self) -> bool {
        matches!(self.code, KeyCode::Escape) && !self.ctrl && !self.alt && !self.platform && !self.shift
    }

    /// Bare Escape or Ctrl-[ (safe in views where Ctrl-C means copy or SIGINT).
    pub(crate) const fn is_vim_cancel(&self) -> bool {
        self.is_escape()
            || (self.ctrl
                && !self.alt
                && !self.platform
                && !self.shift
                && matches!(self.code, KeyCode::Char('[')))
    }

    /// Bare Escape, Ctrl-[, or Ctrl-C (for overlays, pending chords, and popups).
    pub(crate) const fn is_cancel_alias(&self) -> bool {
        self.is_vim_cancel()
            || (self.ctrl
                && !self.alt
                && !self.platform
                && !self.shift
                && matches!(self.code, KeyCode::Char('c')))
    }

    pub(crate) const fn plain_char(&self) -> Option<char> {
        if self.is_plain()
            && let KeyCode::Char(ch) = self.code
        {
            Some(ch)
        } else {
            None
        }
    }
}

fn single_char(s: &str) -> Option<char> {
    let mut chars = s.chars();
    let ch = chars.next()?;
    chars.next().is_none().then_some(ch)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyMatch<Cmd> {
    Exact(Cmd),
    Prefix,
    NoMatch,
}

#[derive(Default)]
pub(crate) struct PendingKeys {
    keys: Vec<Key>,
}

impl PendingKeys {
    pub(crate) fn clear(&mut self) {
        self.keys.clear();
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub(crate) fn first(&self) -> Option<Key> {
        self.keys.first().copied()
    }

    pub(crate) fn push(&mut self, key: Key) {
        self.keys.push(key);
    }

    pub(crate) fn match_table<Cmd: Copy>(&self, bindings: &[(&[Key], Cmd)]) -> KeyMatch<Cmd> {
        let mut is_prefix = false;
        for (seq, cmd) in bindings {
            if *seq == self.keys.as_slice() {
                return KeyMatch::Exact(*cmd);
            }
            if seq.starts_with(self.keys.as_slice()) {
                is_prefix = true;
            }
        }
        if is_prefix {
            KeyMatch::Prefix
        } else {
            KeyMatch::NoMatch
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScrollNav {
    LineUp,
    LineDown,
    HalfUp,
    HalfDown,
    PageUp,
    PageDown,
    Top,
    Bottom,
}

#[derive(Clone, Copy)]
pub(crate) struct ScrollOpts {
    pub jk: bool,
    pub arrows: bool,
    pub ctrl_udbf: bool,
    pub pages: bool,
    pub home_end: bool,
    pub shift_g: bool,
}

impl ScrollNav {
    pub(crate) fn from_keystroke(k: &Keystroke, opts: ScrollOpts) -> Option<Self> {
        let key = Key::from_keystroke(k);
        if key.alt || key.platform {
            return None;
        }
        if key.ctrl {
            if !opts.ctrl_udbf || key.shift {
                return None;
            }
            return match key.code {
                KeyCode::Char('u') => Some(Self::HalfUp),
                KeyCode::Char('d') => Some(Self::HalfDown),
                KeyCode::Char('b') => Some(Self::PageUp),
                KeyCode::Char('f') => Some(Self::PageDown),
                _ => None,
            };
        }
        match key.code {
            KeyCode::Up if opts.arrows && !key.shift => Some(Self::LineUp),
            KeyCode::Down if opts.arrows && !key.shift => Some(Self::LineDown),
            KeyCode::Char('k') if opts.jk => Some(Self::LineUp),
            KeyCode::Char('j') if opts.jk => Some(Self::LineDown),
            KeyCode::PageUp if opts.pages && !key.shift => Some(Self::PageUp),
            KeyCode::PageDown if opts.pages && !key.shift => Some(Self::PageDown),
            KeyCode::Home if opts.home_end && !key.shift => Some(Self::Top),
            KeyCode::End if opts.home_end && !key.shift => Some(Self::Bottom),
            KeyCode::Char('G') if opts.shift_g => Some(Self::Bottom),
            _ => None,
        }
    }
}

/// Returns `true` when the currently focused GPUI input/textarea has an active
/// IME preedit composition, so router shortcuts must not steal Escape/Enter.
pub(crate) fn focused_input_is_composing(window: &mut Window, cx: &mut App) -> bool {
    match window.focused_input(cx) {
        Some(AnyInputState::Input(state)) => state.read(cx).is_composing(),
        Some(AnyInputState::Textarea(state)) => state.read(cx).is_composing(),
        Some(AnyInputState::Editor(state)) => state.read(cx).is_composing(),
        _ => false,
    }
}
