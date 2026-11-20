//! A compositor-owned shortcut is the only way to receive keys from other Wayland apps.
//! The portal can show a consent dialog; never block the UI thread while it is open.

use super::{PttConfig, set_down};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, bail};
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use ashpd::zvariant::{OwnedObjectPath, OwnedValue};
use futures_util::StreamExt;
use parking_lot::Mutex;

// The portal requires a valid desktop application ID (unlike the existing window ID "pyr").
// Register it before any portal call so launching the local binary from a terminal is stable.
const APP_ID: &str = "gg.pyr.Pyr";
const SHORTCUT_ID: &str = "push-to-talk";

/// XDG shortcut keysyms, not device_query names. Mouse buttons are not keyboard triggers.
fn preferred_trigger(key: &str) -> Option<&str> {
    Some(match key {
        "Grave" => "grave",
        "CapsLock" => "Caps_Lock",
        "LControl" => "Control_L",
        "RControl" => "Control_R",
        "LAlt" => "Alt_L",
        "RAlt" => "Alt_R",
        "LShift" => "Shift_L",
        "RShift" => "Shift_R",
        "Space" => "space",
        "Tab" => "Tab",
        "V" | "B" | "T" | "F13" | "F14" | "F15" | "F8" | "F9" | "F10" => key,
        _ => return None,
    })
}

// Compare both identifiers: signals from another session or shortcut must never open our mic.
fn apply_event(session: &str, id: &str, pressed: bool, ours: &str, down: &AtomicBool, on_change: &dyn Fn()) {
    if session == ours && id == SHORTCUT_ID {
        set_down(down, pressed, on_change);
    }
}

async fn changed(current: &PttConfig, config: &Mutex<PttConfig>, stop: &AtomicBool) {
    loop {
        if stop.load(Ordering::Relaxed) || config.lock().revision != current.revision {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub(super) async fn register() -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), ashpd::register_host_app(APP_ID.parse()?))
        .await
        .context("desktop registry did not answer within 5 seconds")?
        .context("register Pyr with the desktop portal (install installer/linux/gg.pyr.Pyr.desktop in ~/.local/share/applications and restart Pyr)")
}

pub(super) async fn watch(
    current: &PttConfig,
    config: &Mutex<PttConfig>,
    stop: &AtomicBool,
    down: &AtomicBool,
    on_change: &dyn Fn(),
    status: &Mutex<String>,
    registered: &mut bool,
) -> anyhow::Result<()> {
    *status.lock() = "Setting up desktop shortcut; confirm the key if your desktop asks…".into();
    on_change();
    // Register only once on ashpd's shared connection. The registry rejects re-registration.
    let connect = async {
        if !*registered {
            register().await?;
            *registered = true;
        }
        let portal = GlobalShortcuts::new().await?;
        let session = portal.create_session().await?;
        Ok::<_, anyhow::Error>((portal, session))
    };
    let (portal, session) = tokio::select! {
        _ = changed(current, config, stop) => return Ok(()),
        result = tokio::time::timeout(Duration::from_secs(5), connect) => result.context("desktop portal did not answer within 5 seconds")??,
    };
    // ashpd 0.11 serializes Session as its object path but does not expose that path publicly.
    let session_path: String = serde_json::from_value(serde_json::to_value(&session)?)?;
    let active = async {
        // One ordered stream for both edges: separate Activated/Deactivated queues could
        // reorder a fast press/release when the worker wakes up after both have arrived.
        let mut events = portal.receive_all_signals().await?;
        let mut closed = session.receive_closed().await?;
        let mut owner_changed = portal.receive_owner_changed().await?;
        let shortcut = NewShortcut::new(SHORTCUT_ID, "Hold to talk in Pyr").preferred_trigger(preferred_trigger(&current.key));
        let response = tokio::time::timeout(Duration::from_secs(120), portal.bind_shortcuts(&session, &[shortcut], None))
            .await
            .context("desktop shortcut confirmation timed out")??
            .response()?;
        let bound = response
            .shortcuts()
            .iter()
            .find(|s| s.id() == SHORTCUT_ID)
            .context("desktop did not bind push-to-talk")?;
        let trigger = bound.trigger_description();
        *status.lock() = if trigger.is_empty() {
            format!(
                "Registered {APP_ID}:{SHORTCUT_ID}. On Hyprland, add its global binding to your Lua config; preferred key: {}.",
                current.key
            )
        } else {
            format!("Desktop shortcut ready: {trigger}")
        };
        tracing::info!(app_id = APP_ID, shortcut_id = SHORTCUT_ID, trigger, "Wayland push-to-talk registered");
        on_change();
        loop {
            tokio::select! {
                _ = closed.next() => bail!("desktop closed the shortcut session"),
                _ = owner_changed.next() => {
                    *registered = false;
                    bail!("desktop portal restarted or disconnected");
                },
                event = events.next() => {
                    let event = event.context("desktop shortcut event stream ended")?;
                    let header = event.header();
                    let pressed = match header.member().map(|m| m.as_str()) {
                        Some("Activated") => true,
                        Some("Deactivated") => false,
                        _ => continue,
                    };
                    let (path, id, _timestamp, _options): (OwnedObjectPath, String, u64, std::collections::HashMap<String, OwnedValue>) = event.body().deserialize()?;
                    apply_event(path.as_str(), &id, pressed, &session_path, down, on_change);
                }
            }
        }
    };
    let result = tokio::select! {
        _ = changed(current, config, stop) => Ok(()),
        result = active => result,
    };
    // Fail closed on cancellation, key changes, session loss, bind denial and shutdown.
    // Audio's existing ptt_release_ms still controls the trailing audio after this edge.
    set_down(down, false, on_change);
    let _ = tokio::time::timeout(Duration::from_secs(1), session.close()).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn every_offered_keyboard_key_has_a_portal_keysym() {
        let expected = [
            "grave",
            "Caps_Lock",
            "Control_L",
            "Control_R",
            "Alt_L",
            "Alt_R",
            "Shift_L",
            "Shift_R",
            "space",
            "Tab",
            "V",
            "B",
            "T",
            "F13",
            "F14",
            "F15",
            "F8",
            "F9",
            "F10",
        ];
        for (name, trigger) in super::super::KEY_CHOICES.iter().take(19).zip(expected) {
            assert_eq!(preferred_trigger(name), Some(trigger), "{name}");
        }
        for key in ["Mouse4", "Mouse5", "bogus", ""] {
            assert_eq!(preferred_trigger(key), None);
        }
        assert!(APP_ID.parse::<ashpd::AppID>().is_ok());
    }

    #[tokio::test]
    async fn fake_portal_stream_filters_sessions_and_preserves_edges() {
        let down = AtomicBool::new(false);
        let calls = AtomicUsize::new(0);
        let callback = || {
            calls.fetch_add(1, Ordering::Relaxed);
        };
        let mut events = futures_util::stream::iter([
            ("other", SHORTCUT_ID, true, false),
            ("ours", "mute", true, false),
            ("ours", SHORTCUT_ID, true, true),
            ("ours", SHORTCUT_ID, true, true), // Repeat is not another edge.
            ("other", SHORTCUT_ID, false, true),
            ("ours", SHORTCUT_ID, false, false),
            ("ours", SHORTCUT_ID, false, false),
            ("ours", SHORTCUT_ID, true, true),
        ]);
        while let Some((path, id, pressed, expected)) = events.next().await {
            apply_event(path, id, pressed, "ours", &down, &callback);
            assert_eq!(down.load(Ordering::Relaxed), expected);
        }
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        // A closed/lost stream releases a held key without waiting for another signal.
        set_down(&down, false, &callback);
        assert!(!down.load(Ordering::Relaxed));
        assert_eq!(calls.load(Ordering::Relaxed), 4);
    }

    #[tokio::test]
    async fn setting_change_and_shutdown_cancel_pending_setup() {
        let current = PttConfig {
            key: "Tab".into(),
            enabled: true,
            revision: 0,
        };
        let config = Mutex::new(current.clone());
        let stop = AtomicBool::new(false);
        config.lock().revision += 1;
        tokio::time::timeout(Duration::from_millis(100), changed(&current, &config, &stop))
            .await
            .unwrap();
        config.lock().revision = 0;
        stop.store(true, Ordering::Relaxed);
        tokio::time::timeout(Duration::from_millis(100), changed(&current, &config, &stop))
            .await
            .unwrap();
    }
}
