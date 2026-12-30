//! 显示或隐藏 ShellRS: the one shortcut that works while another app is in
//! front. The system hears its key, not the window's keymap: Carbon's hot
//! keys on macOS (no accessibility permission asked), `RegisterHotKey` on
//! Windows, X11 on Linux (not Wayland). A press waits until the workspace
//! asks for it (`take_press`), as the CLI's requests do.

use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use gpui_kit::{App, Global};

use crate::i18n::t;

/// The system's hot keys, and the key taken from them now. Only the app
/// has it: tests leave it out, as a key taken from every other app on the
/// computer is not theirs to take.
struct SystemHotkey {
    // Missing only when the production platform could not start its manager.
    // Tests and standalone terminals do not install this global at all.
    manager: Option<GlobalHotKeyManager>,
    registration: Registration,
}

#[derive(Default)]
struct Registration {
    taken: Option<HotKey>,
    failed: Option<String>,
    pending: bool,
}

impl Registration {
    fn apply(
        &mut self,
        keys: Option<&str>,
        register: impl FnOnce(HotKey) -> bool,
        unregister: impl FnOnce(HotKey),
    ) {
        let wanted = keys.and_then(hotkey);
        if self.taken.is_some() && self.taken == wanted {
            return;
        }
        // The editor probes before saving. A later failure (e.g. a race with
        // another app) must not leave the old shortcut active behind the new one.
        if let Some(previous) = self.taken.take() {
            unregister(previous);
        }
        self.taken = wanted.filter(|key| register(*key));
        let failed = keys.filter(|_| self.taken.is_none());
        if self.failed.as_deref() != failed {
            self.failed = failed.map(str::to_owned);
            self.pending = failed.is_some();
        }
    }

    fn take_failure(&mut self) -> Option<&str> {
        if std::mem::take(&mut self.pending) {
            self.failed.as_deref()
        } else {
            None
        }
    }
}

impl Global for SystemHotkey {}

/// Start asking the system for keys; until then `take` keeps none.
pub(super) fn listen(cx: &mut App) {
    cx.set_global(SystemHotkey {
        manager: GlobalHotKeyManager::new().ok(),
        registration: Registration::default(),
    });
}

/// Take `keys` (GPUI's, as `ctrl-alt-space`) from the system, letting go
/// of the key taken before. With none, or keys the system would not give
/// (another app has them), the shortcut is left without one.
pub(super) fn take(keys: Option<&str>, cx: &mut App) {
    if !cx.has_global::<SystemHotkey>() {
        return;
    }
    let state = cx.global_mut::<SystemHotkey>();
    let manager = state.manager.as_ref();
    state.registration.apply(
        keys,
        |key| manager.is_some_and(|manager| manager.register(key).is_ok()),
        |key| {
            if let Some(manager) = manager {
                manager.unregister(key).ok();
            }
        },
    );
}

/// Read after applying the user's locale and shortcuts, once per failed key.
pub(crate) fn take_system_hotkey_warning(cx: &mut App) -> Option<String> {
    cx.try_global::<SystemHotkey>()?
        .registration
        .failed
        .as_ref()?;
    let state = cx.global_mut::<SystemHotkey>();
    let keys = super::key_text(state.registration.take_failure()?, false);
    Some(if state.manager.is_none() {
        t!("hotkey.unavailable", keys = keys).to_string()
    } else {
        t!("hotkey.registration_failed", keys = keys).to_string()
    })
}

/// Whether the system would give `keys`: tried, then given back. Without
/// the system's hot keys (tests) only whether it knows the key.
pub fn system_hotkey_available(keys: &str, cx: &mut App) -> bool {
    let Some(wanted) = hotkey(keys) else {
        return false;
    };
    if !cx.has_global::<SystemHotkey>() {
        return true;
    }
    let state = cx.global::<SystemHotkey>();
    let Some(manager) = &state.manager else {
        return false;
    };
    if state.registration.taken == Some(wanted) {
        return true;
    }
    let free = manager.register(wanted).is_ok();
    if free {
        manager.unregister(wanted).ok();
    }
    free
}

/// Whether the shortcut was pressed since the last time this was asked.
pub fn take_system_hotkey_press() -> bool {
    GlobalHotKeyEvent::receiver()
        .try_iter()
        .filter(|event| event.state == HotKeyState::Pressed)
        .count()
        > 0
}

/// The system's hot key for GPUI's `keys`. The keys are named alike
/// (`space`, `f12`, `up`, `` ` ``), so the text carries over.
fn hotkey(keys: &str) -> Option<HotKey> {
    let keystroke = super::parse_keys(keys).ok()?;
    let modifiers = keystroke.modifiers;
    let mut text = String::new();
    for (held, name) in [
        (modifiers.control, "ctrl"),
        (modifiers.alt, "alt"),
        (modifiers.shift, "shift"),
        (modifiers.platform, "super"),
    ] {
        if held {
            text.push_str(name);
            text.push('+');
        }
    }
    text.push_str(&keystroke.key);
    text.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::{Registration, hotkey};

    #[gpui_kit::test]
    fn a_missing_system_manager_names_the_inactive_hotkey_once(cx: &mut gpui_kit::TestAppContext) {
        crate::i18n::isolate_thread();
        cx.update(|cx| {
            cx.set_global(super::SystemHotkey {
                manager: None,
                registration: Registration::default(),
            });
            for locale in crate::i18n::LOCALES {
                crate::i18n::set_locale(locale);
                super::take(Some("ctrl-alt-f8"), cx);
                let message = super::take_system_hotkey_warning(cx).unwrap();
                assert!(
                    message.contains("ShellLF") && message.contains("F8"),
                    "{message}"
                );
                assert!(super::take_system_hotkey_warning(cx).is_none());
                super::take(None, cx);
            }
        });
    }

    #[test]
    fn registration_failure_warns_once_until_recovery_or_a_different_key() {
        let mut registration = Registration::default();
        let first = Some("ctrl-alt-f8");
        let second = Some("ctrl-alt-f9");
        registration.apply(first, |_| false, |_| unreachable!());
        assert_eq!(registration.take_failure(), first);
        assert_eq!(registration.take_failure(), None);
        registration.apply(first, |_| false, |_| unreachable!());
        assert_eq!(registration.take_failure(), None);
        registration.apply(second, |_| false, |_| unreachable!());
        assert_eq!(registration.take_failure(), second);
        registration.apply(second, |_| true, |_| unreachable!());
        assert_eq!(registration.taken, second.and_then(hotkey));
        registration.apply(
            None,
            |_| unreachable!(),
            |key| assert_eq!(Some(key), second.and_then(hotkey)),
        );
        assert_eq!(registration.taken, None);
        registration.apply(second, |_| false, |_| unreachable!());
        assert_eq!(registration.take_failure(), second);
    }

    #[test]
    fn a_failed_replacement_releases_the_previous_key_and_disabling_clears_the_warning() {
        let mut registration = Registration::default();
        registration.apply(Some("alt-space"), |_| true, |_| unreachable!());
        let mut removed = None;
        registration.apply(Some("ctrl-alt-f9"), |_| false, |old| removed = Some(old));
        assert_eq!(removed, hotkey("alt-space"));
        assert_eq!(registration.taken, None);
        registration.apply(None, |_| unreachable!(), |_| unreachable!());
        assert_eq!(registration.take_failure(), None);
    }

    #[test]
    fn keys_carry_over_to_the_systems_hot_keys() {
        for (keys, expected) in [
            ("alt-space", "alt+space"),
            ("ctrl-`", "ctrl+backquote"),
            ("cmd-shift-k", "shift+super+keyk"),
            ("ctrl-alt-f12", "ctrl+alt+f12"),
            ("f12", "f12"),
        ] {
            assert_eq!(hotkey(keys), expected.parse().ok(), "{keys}");
            assert!(hotkey(keys).is_some(), "{keys}");
        }
        // No key the system knows by that name.
        assert_eq!(hotkey("cmd-}"), None);
    }
}
