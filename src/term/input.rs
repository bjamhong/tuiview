//! Terminal input to remote input.
//!
//! Two things make this more than a lookup table.
//!
//! **Releases.** The remote wants a down and an up for every key. The Kitty keyboard
//! protocol provides both; a terminal without it reports only presses, so the
//! release has to be synthesised straight after. Which of the two we are dealing
//! with is settled by the capability probe rather than guessed at from traffic.
//!
//! **Never release what was not pressed.** Every release is checked against the
//! set of keys we actually sent a press for. Without that, swallowing a key
//! locally -- which the prefix does -- would leak a release for a key the server
//! never saw pressed, and a stuck modifier on the remote is a miserable thing to
//! debug.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};

use super::Metrics;
use super::keysym::{bitmask, keysym, keysym_for_char, us_shifted};
use crate::cli::ScaleMode;
use crate::remote::{Key, Pointer};
use crate::render::Layout;
use crate::ui::theme::Theme;

/// Shortest gap between two motion reports, about 60 a second.
///
/// A pixel-reporting terminal can produce motion far faster than any desktop needs,
/// and every report is a packet. noVNC uses the same 17ms. Button and wheel events
/// are never rate limited, and the last position is always flushed, so nothing is
/// lost -- only intermediate positions the remote would not have noticed.
const MOTION_INTERVAL: Duration = Duration::from_millis(17);

/// Pointer button bits, from RFC 6143 section 7.5.5, which is how they cross the
/// seam in [`Pointer`].
mod button {
    pub const LEFT: u8 = 1 << 0;
    pub const MIDDLE: u8 = 1 << 1;
    pub const RIGHT: u8 = 1 << 2;
    pub const WHEEL_UP: u8 = 1 << 3;
    pub const WHEEL_DOWN: u8 = 1 << 4;
    pub const WHEEL_LEFT: u8 = 1 << 5;
    pub const WHEEL_RIGHT: u8 = 1 << 6;
}

/// A local command, reached through the prefix key or by pointing at the menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Quit,
    FullRefresh,
    Renegotiate,
    /// Step to the next scaling mode.
    CycleMode,
    /// Go straight to one scaling mode. No key reaches this: one binding cannot
    /// name four modes, which is why the key cycles instead. A pointer can name
    /// one, so the menu offers them as a row to choose from.
    Mode(ScaleMode),
    Pan(i32, i32),
    ToggleViewOnly,
    ToggleStats,
    /// Show the command menu, or put it away if it is already up.
    Menu,
    /// Wear a palette. No key reaches this either: it is a choice rather than a step,
    /// so the menu offers the two side by side and a click names one.
    Theme(Theme),
    /// The prefix was pressed twice: send it through to the server.
    SendPrefix,
    /// Make the remote desktop's interface bigger (1), smaller (-1), or its actual
    /// size (0), by asking the server for a smaller or larger desktop and scaling it
    /// to fit. Only does anything where the server can resize.
    Zoom(i8),
}

/// The local lock-key state, as far as the terminal will say.
///
/// `None` means "no idea": a terminal without the Kitty keyboard protocol never
/// mentions lock keys, and an unset bit is then indistinguishable from the key being
/// off. Only when the protocol is in use does absence mean off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LockState {
    pub caps: Option<bool>,
    pub num: Option<bool>,
}

/// What a key event turned into.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyOutcome {
    /// Nothing to do: swallowed, or unmapped.
    Ignored,
    /// Send these to the server, in order.
    Keys(Vec<Key>),
    /// Handle this locally.
    Local(Command),
}

pub struct InputMapper {
    prefix: char,
    /// The terminal reports key releases, so we must not invent them.
    expect_releases: bool,
    /// Pointer positions arrive in pixels rather than cell coordinates.
    pixel_mouse: bool,
    armed: bool,
    /// Keysyms currently pressed as far as the server is concerned.
    held: HashSet<u32>,
    /// Modifier state we have synthesised, for terminals that only report a
    /// bitmask.
    synthesised: KeyModifiers,
    /// Pointer buttons currently down.
    buttons: u8,
    /// Last position sent, to drop duplicate motion.
    last_position: Option<(u16, u16)>,
    /// When the last motion report went out.
    last_motion: Option<Instant>,
    /// A position held back by the rate limit, waiting to be flushed.
    pending_motion: Option<(u16, u16)>,
}

impl InputMapper {
    pub fn new(prefix: char, expect_releases: bool, pixel_mouse: bool) -> Self {
        Self {
            prefix: prefix.to_ascii_lowercase(),
            expect_releases,
            pixel_mouse,
            armed: false,
            held: HashSet::new(),
            synthesised: KeyModifiers::NONE,
            buttons: 0,
            last_position: None,
            last_motion: None,
            pending_motion: None,
        }
    }

    pub fn prefix(&self) -> char {
        self.prefix
    }

    /// The lock-key state this event reports, if the terminal reports any.
    pub fn lock_state(&self, ev: &KeyEvent) -> LockState {
        if !self.expect_releases {
            // No Kitty keyboard protocol, so no lock reporting either, and an absent
            // bit would be read as "off" when it only means "unsaid".
            return LockState::default();
        }
        LockState {
            caps: Some(ev.state.contains(KeyEventState::CAPS_LOCK)),
            num: Some(ev.state.contains(KeyEventState::NUM_LOCK)),
        }
    }

    pub fn is_armed(&self) -> bool {
        self.armed
    }

    /// Is this the prefix key itself?
    fn is_prefix(&self, ev: &KeyEvent) -> bool {
        matches!(ev.code, KeyCode::Char(c)
            if (c.to_ascii_lowercase() == self.prefix || legacy_control(self.prefix) == Some(c))
                && ev.modifiers.contains(KeyModifiers::CONTROL))
    }

    pub fn on_key(&mut self, ev: KeyEvent) -> KeyOutcome {
        // While the prefix is armed, no press reaches the server: the next one is a
        // command. Releases are a different matter. The prefix chord's modifier was
        // pressed as a key in its own right before the prefix key arrived, so
        // swallowing its release leaves it latched on the remote, and every later
        // click becomes a Ctrl-click. `release_if_held` only speaks for keys the
        // server was told about, so the prefix key's own release stays swallowed.
        if self.armed {
            if ev.kind == KeyEventKind::Release {
                return self.release_if_held(ev);
            }
            if ev.kind != KeyEventKind::Press {
                return KeyOutcome::Ignored;
            }
            self.armed = false;
            if self.is_prefix(&ev) {
                return KeyOutcome::Local(Command::SendPrefix);
            }
            return match command_for(ev.code) {
                Some(cmd) => KeyOutcome::Local(cmd),
                None => KeyOutcome::Ignored,
            };
        }

        if self.is_prefix(&ev) {
            if ev.kind == KeyEventKind::Press {
                self.armed = true;
            }
            return KeyOutcome::Ignored;
        }

        self.translate(ev)
    }

    /// A key arriving while the menu has the focus.
    ///
    /// The prefix window still works, because the menu is the list of what it does,
    /// but a keystroke meant for the remote is swallowed rather than sent -- which is
    /// what having the focus means. It has to be swallowed *here* rather than by
    /// dropping what comes back: a press is recorded as held the moment it is
    /// translated, and throwing the event away after that would leave us believing
    /// the server holds a key it was never sent, to be released later out of nowhere.
    ///
    /// Releases are let through for the mirror of that reason. A key pressed before
    /// the menu opened is genuinely down on the remote, and its release is the only
    /// thing that lets go of it.
    pub fn on_key_local(&mut self, ev: KeyEvent) -> KeyOutcome {
        if ev.kind != KeyEventKind::Release && !self.armed && !self.is_prefix(&ev) {
            return KeyOutcome::Ignored;
        }
        self.on_key(ev)
    }

    /// Let go of a key the server was told is down, and say nothing otherwise.
    fn release_if_held(&mut self, ev: KeyEvent) -> KeyOutcome {
        let Some(sym) = keysym(ev.code) else {
            return KeyOutcome::Ignored;
        };
        let mut out = Vec::new();
        self.release_key(&mut out, ev.code, sym);
        if out.is_empty() {
            KeyOutcome::Ignored
        } else {
            KeyOutcome::Keys(out)
        }
    }

    /// Send the prefix chord through to the server, as if it had not been caught.
    pub fn literal_prefix(&mut self) -> Vec<Key> {
        let mut out = Vec::new();
        let ctrl = bitmask::CONTROL;
        let key = super::keysym::keysym_for_char(self.prefix);
        self.press(&mut out, ctrl);
        self.press(&mut out, key);
        self.release(&mut out, key);
        self.release(&mut out, ctrl);
        out
    }

    fn translate(&mut self, ev: KeyEvent) -> KeyOutcome {
        let Some(sym) = keysym(ev.code) else {
            return KeyOutcome::Ignored;
        };
        let sym = shifted_sym(ev.code, ev.modifiers).unwrap_or(sym);
        let mut out = Vec::new();

        // A terminal that cannot report modifier keys in their own right leaves us
        // to infer them from each event's modifier set.
        if !self.expect_releases {
            self.sync_modifiers(&mut out, ev.modifiers);
        } else if ev.kind != KeyEventKind::Release && !matches!(ev.code, KeyCode::Modifier(_)) {
            // One that can still sends a key whose modifier was never pressed when the
            // key is typed for someone rather than on a keyboard, as `rex send-key
            // cmd+r` does. Without this the Mac gets a bare `r`.
            self.press_missing_modifiers(&mut out, ev.modifiers);
        }

        match ev.kind {
            KeyEventKind::Press | KeyEventKind::Repeat => {
                self.press(&mut out, sym);
                if !self.expect_releases {
                    // No release is coming, so make one.
                    self.release(&mut out, sym);
                }
            }
            KeyEventKind::Release => {
                self.release_key(&mut out, ev.code, sym);
                if self.expect_releases {
                    // A modifier pressed for this key goes with it, or every later
                    // click would carry it.
                    self.release_synthesised(&mut out);
                }
            }
        }

        if out.is_empty() {
            KeyOutcome::Ignored
        } else {
            KeyOutcome::Keys(out)
        }
    }

    /// Bring the remote's modifier state in line with the reported bitmask.
    fn sync_modifiers(&mut self, out: &mut Vec<Key>, want: KeyModifiers) {
        for (flag, sym, _) in bitmask::ALL {
            let wanted = want.contains(flag);
            if wanted != self.synthesised.contains(flag) {
                if wanted {
                    self.press(out, sym);
                } else {
                    self.release(out, sym);
                }
                self.synthesised.set(flag, wanted);
            }
        }
    }

    /// Press each modifier in the bitmask that neither of its keys holds down.
    fn press_missing_modifiers(&mut self, out: &mut Vec<Key>, want: KeyModifiers) {
        for (flag, sym, keys) in bitmask::ALL {
            let held =
                self.synthesised.contains(flag) || keys.iter().any(|k| self.held.contains(k));
            if want.contains(flag) && !held {
                self.press(out, sym);
                self.synthesised.insert(flag);
            }
        }
    }

    /// Let go of the modifiers pressed by `press_missing_modifiers`.
    fn release_synthesised(&mut self, out: &mut Vec<Key>) {
        for (flag, sym, _) in bitmask::ALL {
            if self.synthesised.contains(flag) {
                self.release(out, sym);
            }
        }
        self.synthesised = KeyModifiers::NONE;
    }

    fn press(&mut self, out: &mut Vec<Key>, sym: u32) {
        self.held.insert(sym);
        out.push(Key {
            keysym: sym,
            down: true,
        });
    }

    /// Release a key. Shift may have been let go before the key, so a key that went
    /// down as its shifted character (`@`) is released as that too.
    fn release_key(&mut self, out: &mut Vec<Key>, code: KeyCode, sym: u32) {
        self.release(out, sym);
        if let KeyCode::Char(c) = code
            && let Some(shifted) = us_shifted(c)
        {
            self.release(out, keysym_for_char(shifted));
        }
    }

    /// Release a key, but only if we told the server it was down.
    fn release(&mut self, out: &mut Vec<Key>, sym: u32) {
        if self.held.remove(&sym) {
            out.push(Key {
                keysym: sym,
                down: false,
            });
        }
    }

    /// Release everything still held. Called when leaving, losing focus, or
    /// reconnecting: a modifier left down on the remote outlives us.
    pub fn release_all(&mut self) -> Vec<Key> {
        let mut out: Vec<_> = self
            .held
            .drain()
            .map(|sym| Key {
                keysym: sym,
                down: false,
            })
            .collect();
        // Deterministic order makes the traffic reproducible in tests and logs.
        out.sort_by_key(|e| e.keysym);
        self.synthesised = KeyModifiers::NONE;
        out
    }

    /// The terminal pixel this event happened at.
    ///
    /// Mode 1016 reports pixels in the same framing as 1006, so crossterm's column and
    /// row *are* pixels. Without it, the middle of the cell is as close as cell
    /// resolution can get.
    pub fn terminal_pixel(&self, ev: &MouseEvent, metrics: &Metrics) -> (u32, u32) {
        if self.pixel_mouse {
            (u32::from(ev.column), u32::from(ev.row))
        } else {
            (
                u32::from(ev.column) * metrics.cell_w + metrics.cell_w / 2,
                u32::from(ev.row) * metrics.cell_h + metrics.cell_h / 2,
            )
        }
    }

    /// The zero-based cell this event happened on.
    ///
    /// Through the pixel position rather than straight from the event, because with
    /// mode 1016 in force the event carries pixels, and the chrome is addressed in
    /// cells. The round trip is exact for a terminal without it: the middle of a
    /// cell divides back to the cell it came from.
    pub fn terminal_cell(&self, ev: &MouseEvent, metrics: &Metrics) -> (u16, u16) {
        let (x, y) = self.terminal_pixel(ev, metrics);
        (
            (x / metrics.cell_w.max(1)).min(u32::from(u16::MAX)) as u16,
            (y / metrics.cell_h.max(1)).min(u32::from(u16::MAX)) as u16,
        )
    }

    /// Translate a mouse event, returning the pointer events to send.
    ///
    /// Returns nothing when the pointer is outside the drawn image, so a click on
    /// the letterbox is not reported as a click on the nearest edge.
    pub fn on_mouse(&mut self, ev: MouseEvent, layout: &Layout, metrics: &Metrics) -> Vec<Pointer> {
        let (tx, ty) = self.terminal_pixel(&ev, metrics);
        let Some((x, y)) = layout.terminal_px_to_src(tx, ty) else {
            return Vec::new();
        };

        let mut out = Vec::new();
        match ev.kind {
            // A button transition must never be held back, and must not land at a
            // stale position, so anything the rate limit was holding goes first.
            MouseEventKind::Down(b) => {
                self.flush_pending(&mut out);
                self.buttons |= button_bit(b);
            }
            MouseEventKind::Up(b) => {
                self.flush_pending(&mut out);
                self.buttons &= !button_bit(b);
            }
            MouseEventKind::Drag(_) | MouseEventKind::Moved => {
                // Nothing but the position changed; drop it if it did not.
                if self.last_position == Some((x, y)) {
                    return Vec::new();
                }
                // Too soon since the last report: remember where the pointer got
                // to and let the next tick send it.
                if let Some(last) = self.last_motion
                    && last.elapsed() < MOTION_INTERVAL
                {
                    self.pending_motion = Some((x, y));
                    return Vec::new();
                }
                self.last_motion = Some(Instant::now());
            }
            MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight => {
                self.flush_pending(&mut out);
                // A wheel notch is a click: press the wheel bit and let go.
                let bit = match ev.kind {
                    MouseEventKind::ScrollUp => button::WHEEL_UP,
                    MouseEventKind::ScrollDown => button::WHEEL_DOWN,
                    MouseEventKind::ScrollLeft => button::WHEEL_LEFT,
                    _ => button::WHEEL_RIGHT,
                };
                self.last_position = Some((x, y));
                out.push(Pointer {
                    x,
                    y,
                    buttons: self.buttons | bit,
                });
                out.push(Pointer {
                    x,
                    y,
                    buttons: self.buttons,
                });
                return out;
            }
        }

        self.last_position = Some((x, y));
        out.push(Pointer {
            x,
            y,
            buttons: self.buttons,
        });
        out
    }

    /// Send a position the rate limit held back, if enough time has passed.
    ///
    /// Called from the render tick, so a pointer that stops moving still ends up
    /// where the user left it.
    pub fn flush_motion(&mut self) -> Option<Pointer> {
        let (x, y) = self.pending_motion?;
        if let Some(last) = self.last_motion
            && last.elapsed() < MOTION_INTERVAL
        {
            return None;
        }
        self.pending_motion = None;
        self.last_motion = Some(Instant::now());
        self.last_position = Some((x, y));
        Some(Pointer {
            x,
            y,
            buttons: self.buttons,
        })
    }

    /// Emit a held-back position immediately, before an event that must not be
    /// reordered behind it.
    fn flush_pending(&mut self, out: &mut Vec<Pointer>) {
        if let Some((x, y)) = self.pending_motion.take() {
            self.last_motion = Some(Instant::now());
            self.last_position = Some((x, y));
            out.push(Pointer {
                x,
                y,
                buttons: self.buttons,
            });
        }
    }

    /// Let go of every pointer button, for the same reason as `release_all`.
    pub fn release_buttons(&mut self) -> Option<Pointer> {
        if self.buttons == 0 {
            return None;
        }
        self.buttons = 0;
        self.pending_motion = None;
        let (x, y) = self.last_position.unwrap_or((0, 0));
        Some(Pointer { x, y, buttons: 0 })
    }
}

fn button_bit(b: MouseButton) -> u8 {
    match b {
        MouseButton::Left => button::LEFT,
        MouseButton::Middle => button::MIDDLE,
        MouseButton::Right => button::RIGHT,
    }
}

/// How a terminal without the Kitty keyboard protocol reports Control with one of the
/// four symbols that share a control byte with a digit: Ctrl+] is byte 0x1d, which is
/// also Ctrl+5, and crossterm names it the digit.
/// The keysym to send for a character typed with Shift: the character the key makes
/// (see [`us_shifted`]). Not with Control, Alt or Super, where the key is a shortcut.
fn shifted_sym(code: KeyCode, mods: KeyModifiers) -> Option<u32> {
    let KeyCode::Char(c) = code else {
        return None;
    };
    let others =
        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META;
    if !mods.contains(KeyModifiers::SHIFT) || mods.intersects(others) {
        return None;
    }
    us_shifted(c).map(keysym_for_char)
}

fn legacy_control(c: char) -> Option<char> {
    match c {
        '\\' => Some('4'),
        ']' => Some('5'),
        '^' => Some('6'),
        '_' => Some('7'),
        _ => None,
    }
}

/// The command bound to a key in the prefix window.
fn command_for(code: KeyCode) -> Option<Command> {
    Some(match code {
        KeyCode::Char('q') => Command::Quit,
        KeyCode::Char('f') => Command::FullRefresh,
        KeyCode::Char('r') => Command::Renegotiate,
        KeyCode::Char('m') => Command::CycleMode,
        KeyCode::Char('v') => Command::ToggleViewOnly,
        KeyCode::Char('c') => Command::ToggleStats,
        // Nothing else opens the menu, and the menu is where the rest of these are
        // listed, so this is the one binding worth remembering -- which is why it is
        // the one the status line names.
        KeyCode::Char('p') => Command::Menu,
        // Like Cmd-plus and Cmd-minus, which the terminal keeps for its own font.
        KeyCode::Char('+') | KeyCode::Char('=') => Command::Zoom(1),
        KeyCode::Char('-') | KeyCode::Char('_') => Command::Zoom(-1),
        KeyCode::Char('0') => Command::Zoom(0),
        KeyCode::Left => Command::Pan(-1, 0),
        KeyCode::Right => Command::Pan(1, 0),
        KeyCode::Up => Command::Pan(0, -1),
        KeyCode::Down => Command::Pan(0, 1),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::Layout;

    fn key(code: KeyCode, kind: KeyEventKind, mods: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: mods,
            kind,
            state: crossterm::event::KeyEventState::NONE,
        }
    }

    fn press(code: KeyCode) -> KeyEvent {
        key(code, KeyEventKind::Press, KeyModifiers::NONE)
    }

    fn release(code: KeyCode) -> KeyEvent {
        key(code, KeyEventKind::Release, KeyModifiers::NONE)
    }

    fn ctrl(c: char, kind: KeyEventKind) -> KeyEvent {
        key(KeyCode::Char(c), kind, KeyModifiers::CONTROL)
    }

    fn metrics() -> Metrics {
        Metrics {
            cols: 200,
            rows: 50,
            px_w: 1600,
            px_h: 850,
            cell_w: 8,
            cell_h: 17,
        }
    }

    fn native_layout() -> Layout {
        let m = metrics();
        let (w, h) = m.image_area();
        Layout::compute(&m, ScaleMode::Native, w, h, (0, 0))
    }

    #[test]
    fn a_key_press_and_release_pass_straight_through() {
        let mut input = InputMapper::new('a', true, true);
        assert_eq!(
            input.on_key(press(KeyCode::Char('x'))),
            KeyOutcome::Keys(vec![Key {
                keysym: 0x78,
                down: true
            }])
        );
        assert_eq!(
            input.on_key(release(KeyCode::Char('x'))),
            KeyOutcome::Keys(vec![Key {
                keysym: 0x78,
                down: false
            }])
        );
    }

    #[test]
    fn shift_2_types_an_at_sign() {
        let mut input = InputMapper::new('a', true, true);
        let shift = |kind| key(KeyCode::Char('2'), kind, KeyModifiers::SHIFT);
        let KeyOutcome::Keys(down) = input.on_key(shift(KeyEventKind::Press)) else {
            panic!("expected key events");
        };
        assert_eq!(
            down.last().map(|k| (k.keysym, k.down)),
            Some((0x40, true)),
            "{down:?}"
        );
        let KeyOutcome::Keys(up) = input.on_key(shift(KeyEventKind::Release)) else {
            panic!("expected key events");
        };
        assert!(
            up.contains(&Key {
                keysym: 0x40,
                down: false
            }),
            "{up:?}"
        );
    }

    #[test]
    fn at_sign_is_released_even_if_shift_went_up_first() {
        let mut input = InputMapper::new('a', true, true);
        input.on_key(key(
            KeyCode::Char('2'),
            KeyEventKind::Press,
            KeyModifiers::SHIFT,
        ));
        let KeyOutcome::Keys(up) = input.on_key(release(KeyCode::Char('2'))) else {
            panic!("expected key events");
        };
        assert!(
            up.contains(&Key {
                keysym: 0x40,
                down: false
            }),
            "{up:?}"
        );
        assert!(input.release_all().is_empty(), "nothing is left held");
    }

    #[test]
    fn shortcuts_keep_the_key_itself() {
        let mut input = InputMapper::new('a', true, true);
        let KeyOutcome::Keys(down) = input.on_key(key(
            KeyCode::Char('2'),
            KeyEventKind::Press,
            KeyModifiers::SHIFT | KeyModifiers::SUPER,
        )) else {
            panic!("expected key events");
        };
        assert!(down.iter().any(|k| k.keysym == 0x32 && k.down), "{down:?}");
        assert!(!down.iter().any(|k| k.keysym == 0x40), "{down:?}");
    }

    #[test]
    fn a_terminal_without_releases_gets_a_synthesised_one() {
        let mut input = InputMapper::new('a', false, true);
        let KeyOutcome::Keys(events) = input.on_key(press(KeyCode::Char('x'))) else {
            panic!("expected key events");
        };
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(events[0].down);
        assert!(!events[1].down);
        assert_eq!(events[0].keysym, events[1].keysym);
    }

    #[test]
    fn modifiers_are_synthesised_only_when_the_terminal_cannot_report_them() {
        let mut input = InputMapper::new('a', false, true);
        let KeyOutcome::Keys(events) = input.on_key(key(
            KeyCode::Char('c'),
            KeyEventKind::Press,
            KeyModifiers::SHIFT,
        )) else {
            panic!("expected key events");
        };
        // Shift down, C down, C up (the capital: Shift+c arrives as `c` otherwise).
        // Shift stays down until it is reported gone.
        assert_eq!(
            events[0],
            Key {
                keysym: bitmask::SHIFT,
                down: true
            }
        );
        assert_eq!(events[1].keysym, 0x43);
        assert!(!events[2].down);

        // Now without shift: it has to be released.
        let KeyOutcome::Keys(events) = input.on_key(press(KeyCode::Char('c'))) else {
            panic!("expected key events");
        };
        assert_eq!(
            events[0],
            Key {
                keysym: bitmask::SHIFT,
                down: false
            }
        );
    }

    #[test]
    fn a_modifier_only_in_the_bitmask_is_pressed_around_its_key() {
        // What `rex send-key cmd+r` sends: R with Super set, and no Super key.
        let mut input = InputMapper::new('a', true, true);
        let cmd_r = |kind| key(KeyCode::Char('r'), kind, KeyModifiers::SUPER);
        let down = |keysym| Key { keysym, down: true };
        let up = |keysym| Key {
            keysym,
            down: false,
        };

        assert_eq!(
            input.on_key(cmd_r(KeyEventKind::Press)),
            KeyOutcome::Keys(vec![down(bitmask::SUPER), down(0x72)])
        );
        assert_eq!(
            input.on_key(cmd_r(KeyEventKind::Repeat)),
            KeyOutcome::Keys(vec![down(0x72)]),
            "a repeat must not press Super again"
        );
        assert_eq!(
            input.on_key(cmd_r(KeyEventKind::Release)),
            KeyOutcome::Keys(vec![up(0x72), up(bitmask::SUPER)]),
            "Super goes up with the key, or the next click is a Cmd-click"
        );
        assert_eq!(
            input.on_key(press(KeyCode::Char('r'))),
            KeyOutcome::Keys(vec![down(0x72)])
        );
    }

    #[test]
    fn a_terminal_with_the_keyboard_protocol_sends_its_own_modifier_keys() {
        // The modifier arrives as a key in its own right, so inferring it from the
        // bitmask as well would press it twice.
        let mut input = InputMapper::new('a', true, true);
        let KeyOutcome::Keys(events) = input.on_key(key(
            KeyCode::Modifier(crossterm::event::ModifierKeyCode::LeftControl),
            KeyEventKind::Press,
            KeyModifiers::CONTROL,
        )) else {
            panic!("expected key events");
        };
        assert_eq!(
            events,
            vec![Key {
                keysym: 0xffe3,
                down: true
            }]
        );

        let KeyOutcome::Keys(events) = input.on_key(key(
            KeyCode::Char('c'),
            KeyEventKind::Press,
            KeyModifiers::CONTROL,
        )) else {
            panic!("expected key events");
        };
        assert_eq!(
            events,
            vec![Key {
                keysym: 0x63,
                down: true
            }],
            "the modifier must not be pressed a second time"
        );
    }

    #[test]
    fn a_release_is_never_sent_for_a_key_that_was_not_pressed() {
        // This is what keeps a swallowed prefix chord from leaking a stray release
        // and leaving a modifier stuck on the remote.
        let mut input = InputMapper::new('a', true, true);
        assert_eq!(
            input.on_key(release(KeyCode::Char('z'))),
            KeyOutcome::Ignored
        );
        assert_eq!(
            input.on_key(release(KeyCode::Modifier(
                crossterm::event::ModifierKeyCode::LeftControl
            ))),
            KeyOutcome::Ignored
        );
    }

    #[test]
    fn the_prefix_arms_and_the_next_key_is_a_command() {
        let mut input = InputMapper::new('a', true, true);
        assert_eq!(
            input.on_key(ctrl('a', KeyEventKind::Press)),
            KeyOutcome::Ignored
        );
        assert!(input.is_armed());
        // The release of the chord is swallowed too.
        assert_eq!(
            input.on_key(ctrl('a', KeyEventKind::Release)),
            KeyOutcome::Ignored
        );
        assert!(input.is_armed());
        assert_eq!(
            input.on_key(press(KeyCode::Char('q'))),
            KeyOutcome::Local(Command::Quit)
        );
        assert!(!input.is_armed());
    }

    #[test]
    fn the_prefix_does_not_leave_its_modifier_held_on_the_remote() {
        // The Control press reaches the server as a key of its own, before anything
        // knows a prefix chord is coming. Swallowing its release would latch Control
        // down on the remote and turn every later click into a Ctrl-click.
        let mut input = InputMapper::new('a', true, true);
        let ctrl_l = KeyCode::Modifier(crossterm::event::ModifierKeyCode::LeftControl);
        input.on_key(key(ctrl_l, KeyEventKind::Press, KeyModifiers::CONTROL));
        input.on_key(ctrl('a', KeyEventKind::Press));
        assert!(input.is_armed());

        // The prefix key's own release is still swallowed: it was never pressed.
        assert_eq!(
            input.on_key(ctrl('a', KeyEventKind::Release)),
            KeyOutcome::Ignored
        );
        assert_eq!(
            input.on_key(key(ctrl_l, KeyEventKind::Release, KeyModifiers::NONE)),
            KeyOutcome::Keys(vec![Key {
                keysym: 0xffe3,
                down: false
            }])
        );
        assert!(input.is_armed(), "the window is still open for a command");
        assert!(input.release_all().is_empty(), "nothing left held");
    }

    #[test]
    fn the_prefix_twice_sends_it_through() {
        let mut input = InputMapper::new('a', true, true);
        input.on_key(ctrl('a', KeyEventKind::Press));
        assert_eq!(
            input.on_key(ctrl('a', KeyEventKind::Press)),
            KeyOutcome::Local(Command::SendPrefix)
        );
        let events = input.literal_prefix();
        assert_eq!(events.len(), 4);
        assert_eq!(
            events[0],
            Key {
                keysym: bitmask::CONTROL,
                down: true
            }
        );
        assert_eq!(events[1].keysym, 0x61);
        assert!(!events[3].down);
        // And nothing is left held afterwards.
        assert!(input.release_all().is_empty());
    }

    #[test]
    fn ctrl_bracket_is_the_prefix_whichever_way_the_terminal_says_it() {
        for kitty in [true, false] {
            for ev in [
                // The Kitty keyboard protocol names the key.
                ctrl(']', KeyEventKind::Press),
                // A plain terminal sends byte 0x1d, which crossterm calls Ctrl+5.
                ctrl('5', KeyEventKind::Press),
            ] {
                let mut input = InputMapper::new(']', kitty, true);
                assert_eq!(input.on_key(ev), KeyOutcome::Ignored);
                assert!(input.is_armed(), "{ev:?} should arm the prefix");
                assert_eq!(
                    input.on_key(ctrl('q', KeyEventKind::Press)),
                    KeyOutcome::Local(Command::Quit)
                );
            }
        }
        // And Ctrl+A is an ordinary key again: start of line, on the remote.
        let mut input = InputMapper::new(']', false, true);
        assert!(matches!(
            input.on_key(ctrl('a', KeyEventKind::Press)),
            KeyOutcome::Keys(_)
        ));
    }

    #[test]
    fn the_prefix_then_ctrl_q_quits_and_ctrl_c_alone_goes_to_the_remote() {
        // Holding Control through both keys is the easy way to type the pair, and the
        // way to leave that cannot stop a program on the remote by accident: Ctrl+C on
        // its own is the remote's, as any key outside the prefix window is.
        let mut input = InputMapper::new('a', false, true);
        input.on_key(ctrl('a', KeyEventKind::Press));
        assert_eq!(
            input.on_key(ctrl('q', KeyEventKind::Press)),
            KeyOutcome::Local(Command::Quit)
        );
        let KeyOutcome::Keys(keys) = input.on_key(ctrl('c', KeyEventKind::Press)) else {
            panic!("Ctrl+C must reach the remote");
        };
        assert!(keys.iter().any(|k| k.keysym == 0x63 && k.down), "{keys:?}");
    }

    #[test]
    fn an_unbound_key_in_the_prefix_window_does_nothing() {
        let mut input = InputMapper::new('a', true, true);
        input.on_key(ctrl('a', KeyEventKind::Press));
        assert_eq!(input.on_key(press(KeyCode::Char('%'))), KeyOutcome::Ignored);
        assert!(!input.is_armed(), "the window closes either way");
    }

    #[test]
    fn prefix_commands_cover_the_documented_bindings() {
        assert_eq!(command_for(KeyCode::Char('q')), Some(Command::Quit));
        assert_eq!(command_for(KeyCode::Char('f')), Some(Command::FullRefresh));
        assert_eq!(command_for(KeyCode::Char('r')), Some(Command::Renegotiate));
        assert_eq!(command_for(KeyCode::Char('m')), Some(Command::CycleMode));
        assert_eq!(command_for(KeyCode::Char('+')), Some(Command::Zoom(1)));
        assert_eq!(command_for(KeyCode::Char('=')), Some(Command::Zoom(1)));
        assert_eq!(command_for(KeyCode::Char('-')), Some(Command::Zoom(-1)));
        assert_eq!(command_for(KeyCode::Char('0')), Some(Command::Zoom(0)));
        assert_eq!(command_for(KeyCode::Left), Some(Command::Pan(-1, 0)));
        assert_eq!(
            command_for(KeyCode::Char('v')),
            Some(Command::ToggleViewOnly)
        );
        assert_eq!(command_for(KeyCode::Char('c')), Some(Command::ToggleStats));
        // The menu, and the only key that opens it.
        assert_eq!(command_for(KeyCode::Char('p')), Some(Command::Menu));
        assert!(
            ('a'..='z')
                .filter(|c| command_for(KeyCode::Char(*c)) == Some(Command::Menu))
                .eq(['p']),
            "more than one key opens the menu, or none does"
        );
        for gone in ['h', '?'] {
            assert_eq!(command_for(KeyCode::Char(gone)), None, "{gone} still binds");
        }
    }

    #[test]
    fn the_menu_swallows_what_would_have_reached_the_remote() {
        let mut input = InputMapper::new('a', true, true);
        assert_eq!(
            input.on_key_local(press(KeyCode::Char('x'))),
            KeyOutcome::Ignored
        );
        assert_eq!(
            input.on_key_local(release(KeyCode::Char('x'))),
            KeyOutcome::Ignored
        );
        // The point of swallowing it here rather than dropping what comes back: a
        // translated press is recorded as held, and would be released later for a key
        // the server was never told about.
        assert!(
            input.release_all().is_empty(),
            "a swallowed press must not be remembered as held"
        );
    }

    #[test]
    fn the_menu_still_lets_go_of_a_key_held_before_it_opened() {
        let mut input = InputMapper::new('a', true, true);
        let KeyOutcome::Keys(_) = input.on_key(press(KeyCode::Char('x'))) else {
            panic!("the press should have gone to the remote");
        };
        let KeyOutcome::Keys(events) = input.on_key_local(release(KeyCode::Char('x'))) else {
            panic!("the release was swallowed, so the key stays down on the remote");
        };
        assert_eq!(events.len(), 1);
        assert!(!events[0].down);
        assert!(input.release_all().is_empty(), "and it is no longer held");
    }

    #[test]
    fn the_prefix_window_works_while_the_menu_is_up() {
        // The menu is the list of what the prefix does, so the keys it lists have to
        // work while it is being read.
        let mut input = InputMapper::new('a', true, true);
        assert_eq!(
            input.on_key_local(ctrl('a', KeyEventKind::Press)),
            KeyOutcome::Ignored
        );
        assert!(input.is_armed());
        assert_eq!(
            input.on_key_local(press(KeyCode::Char('q'))),
            KeyOutcome::Local(Command::Quit)
        );
    }

    #[test]
    fn release_all_lets_go_of_everything_still_down() {
        let mut input = InputMapper::new('a', true, true);
        input.on_key(press(KeyCode::Char('a')));
        input.on_key(press(KeyCode::Char('b')));
        input.on_key(key(
            KeyCode::Modifier(crossterm::event::ModifierKeyCode::LeftControl),
            KeyEventKind::Press,
            KeyModifiers::CONTROL,
        ));
        let released = input.release_all();
        assert_eq!(released.len(), 3);
        assert!(released.iter().all(|e| !e.down));
        assert_eq!(released.last().unwrap().keysym, 0xffe3);
        assert!(input.release_all().is_empty(), "and only once");
    }

    #[test]
    fn pointer_position_is_pixel_exact_with_mode_1016() {
        let mut input = InputMapper::new('a', true, true);
        let layout = native_layout();
        let events = input.on_mouse(
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: 37,
                row: 91,
                modifiers: KeyModifiers::NONE,
            },
            &layout,
            &metrics(),
        );
        assert_eq!(events.len(), 1);
        assert_eq!((events[0].x, events[0].y), (37, 91));
    }

    #[test]
    fn without_mode_1016_the_pointer_aims_at_the_cell_centre() {
        let mut input = InputMapper::new('a', true, false);
        let layout = native_layout();
        let events = input.on_mouse(
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: 4,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            &layout,
            &metrics(),
        );
        assert_eq!((events[0].x, events[0].y), (4 * 8 + 4, 5 * 17 + 8));
    }

    #[test]
    fn the_cell_under_the_pointer_is_found_either_way_round() {
        // What the menu is hit-tested against. With mode 1016 the event carries
        // pixels and has to be divided back down; without it the event is already
        // cells, and going out to the middle of one and back has to land on the cell
        // it started from.
        let m = metrics();
        let at = |column, row| MouseEvent {
            kind: MouseEventKind::Moved,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let pixels = InputMapper::new('a', true, true);
        assert_eq!(pixels.terminal_cell(&at(0, 0), &m), (0, 0));
        assert_eq!(
            pixels.terminal_cell(&at(8 * 12 + 3, 17 * 7 + 9), &m),
            (12, 7)
        );

        let cells = InputMapper::new('a', true, false);
        for (col, row) in [(0, 0), (12, 7), (m.cols - 1, m.rows - 1)] {
            assert_eq!(cells.terminal_cell(&at(col, row), &m), (col, row));
        }
    }

    #[test]
    fn buttons_accumulate_and_clear() {
        let mut input = InputMapper::new('a', true, true);
        let layout = native_layout();
        let m = metrics();
        let at = |kind| MouseEvent {
            kind,
            column: 10,
            row: 10,
            modifiers: KeyModifiers::NONE,
        };

        let e = input.on_mouse(at(MouseEventKind::Down(MouseButton::Left)), &layout, &m);
        assert_eq!(e[0].buttons, button::LEFT);
        let e = input.on_mouse(at(MouseEventKind::Down(MouseButton::Right)), &layout, &m);
        assert_eq!(e[0].buttons, button::LEFT | button::RIGHT);
        let e = input.on_mouse(at(MouseEventKind::Up(MouseButton::Left)), &layout, &m);
        assert_eq!(e[0].buttons, button::RIGHT);

        let stop = input.release_buttons().unwrap();
        assert_eq!(stop.buttons, 0);
        assert!(input.release_buttons().is_none());
    }

    #[test]
    fn a_wheel_notch_is_a_press_and_a_release() {
        let mut input = InputMapper::new('a', true, true);
        let layout = native_layout();
        let events = input.on_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
            &layout,
            &metrics(),
        );
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].buttons, button::WHEEL_UP);
        assert_eq!(events[1].buttons, 0);
    }

    #[test]
    fn a_wheel_notch_while_dragging_keeps_the_held_button() {
        let mut input = InputMapper::new('a', true, true);
        let layout = native_layout();
        let m = metrics();
        input.on_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
            &layout,
            &m,
        );
        let events = input.on_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
            &layout,
            &m,
        );
        assert_eq!(events[0].buttons, button::LEFT | button::WHEEL_DOWN);
        assert_eq!(events[1].buttons, button::LEFT);
    }

    #[test]
    fn motion_is_rate_limited_and_the_last_position_still_arrives() {
        // A pixel-reporting terminal can emit motion far faster than any desktop
        // needs. Intermediate positions may be dropped; the final one may not.
        let mut input = InputMapper::new('a', true, true);
        let layout = native_layout();
        let m = metrics();
        let at = |col| MouseEvent {
            kind: MouseEventKind::Moved,
            column: col,
            row: 10,
            modifiers: KeyModifiers::NONE,
        };

        assert_eq!(
            input.on_mouse(at(10), &layout, &m).len(),
            1,
            "first move goes"
        );
        assert!(
            input.on_mouse(at(11), &layout, &m).is_empty(),
            "a move straight after must be held back"
        );
        assert!(input.on_mouse(at(12), &layout, &m).is_empty());

        // Nothing to flush until the interval has passed, and then exactly the
        // last position.
        assert!(input.flush_motion().is_none());
        std::thread::sleep(MOTION_INTERVAL + Duration::from_millis(2));
        let flushed = input.flush_motion().expect("the last position must arrive");
        assert_eq!((flushed.x, flushed.y), (12, 10));
        assert!(input.flush_motion().is_none(), "and only once");
    }

    #[test]
    fn a_click_flushes_held_back_motion_first() {
        // Otherwise the button would land wherever the last report happened to be,
        // which is the classic off-by-a-few-pixels click bug.
        let mut input = InputMapper::new('a', true, true);
        let layout = native_layout();
        let m = metrics();
        let ev = |kind, col| MouseEvent {
            kind,
            column: col,
            row: 20,
            modifiers: KeyModifiers::NONE,
        };

        input.on_mouse(ev(MouseEventKind::Moved, 30), &layout, &m);
        assert!(
            input
                .on_mouse(ev(MouseEventKind::Moved, 44), &layout, &m)
                .is_empty()
        );

        let events = input.on_mouse(ev(MouseEventKind::Down(MouseButton::Left), 44), &layout, &m);
        assert_eq!(
            events.len(),
            2,
            "the held position, then the click: {events:?}"
        );
        assert_eq!((events[0].x, events[0].buttons), (44, 0));
        assert_eq!((events[1].x, events[1].buttons), (44, button::LEFT));
    }

    #[test]
    fn a_wheel_notch_is_never_held_back() {
        let mut input = InputMapper::new('a', true, true);
        let layout = native_layout();
        let m = metrics();
        input.on_mouse(
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: 5,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            &layout,
            &m,
        );
        let events = input.on_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 6,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            &layout,
            &m,
        );
        assert!(
            events.iter().any(|e| e.buttons == button::WHEEL_UP),
            "the notch must go out immediately: {events:?}"
        );
    }

    #[test]
    fn releasing_buttons_drops_any_held_back_motion() {
        let mut input = InputMapper::new('a', true, true);
        let layout = native_layout();
        let m = metrics();
        input.on_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
            &layout,
            &m,
        );
        input.on_mouse(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 2,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
            &layout,
            &m,
        );
        assert!(input.release_buttons().is_some());
        std::thread::sleep(MOTION_INTERVAL + Duration::from_millis(2));
        assert!(
            input.flush_motion().is_none(),
            "a stale position must not follow the button release"
        );
    }

    #[test]
    fn repeated_motion_at_the_same_pixel_is_dropped() {
        let mut input = InputMapper::new('a', true, true);
        let layout = native_layout();
        let m = metrics();
        let ev = MouseEvent {
            kind: MouseEventKind::Moved,
            column: 20,
            row: 20,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(input.on_mouse(ev, &layout, &m).len(), 1);
        assert!(input.on_mouse(ev, &layout, &m).is_empty());
    }

    #[test]
    fn a_pointer_outside_the_image_is_not_reported() {
        let m = metrics();
        // A letterboxed layout: the image does not fill the area.
        let layout = Layout::compute(&m, ScaleMode::Fit, 1920, 1080, (0, 0));
        let mut input = InputMapper::new('a', true, true);
        assert!(
            input
                .on_mouse(
                    MouseEvent {
                        kind: MouseEventKind::Moved,
                        column: 0,
                        row: 0,
                        modifiers: KeyModifiers::NONE,
                    },
                    &layout,
                    &m,
                )
                .is_empty(),
            "the top-left corner is letterbox, not desktop"
        );
    }
}
