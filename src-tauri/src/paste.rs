//! Delivers a finished transcript to the app the user is typing in: the text is put
//! on the clipboard, ⌘V is synthesized, and the previous clipboard is restored.

use std::sync::Once;

use serde::Serialize;

use crate::{permissions, settings::Preferences};

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// Pasted into the focused app.
    Pasted,
    /// Left on the clipboard, because Touchless itself was focused.
    Copied,
    /// Left on the clipboard, because macOS doesn't let Touchless paste.
    NeedsAccessibility,
    /// Only saved to history.
    Saved,
}

/// Blocks for a moment while the target app reacts; run it off the async runtime.
pub fn deliver(
    text: &str,
    preferences: &Preferences,
    touchless_focused: bool,
) -> Result<Delivery, String> {
    if !preferences.auto_paste {
        return Ok(Delivery::Saved);
    }
    if touchless_focused {
        platform::copy(text)?;
        return Ok(Delivery::Copied);
    }
    if !permissions::accessibility_granted() {
        platform::copy(text)?;
        // The pop-up can't be clicked, so let macOS offer the way to its settings.
        static ASKED: Once = Once::new();
        ASKED.call_once(|| {
            permissions::request_accessibility();
        });
        return Ok(Delivery::NeedsAccessibility);
    }
    platform::paste(text, preferences.restore_clipboard)?;
    Ok(Delivery::Pasted)
}

pub fn copy(text: &str) -> Result<(), String> {
    platform::copy(text)
}

#[cfg(target_os = "macos")]
mod platform {
    use std::{sync::Mutex, thread, time::Duration};

    use core_graphics::{
        event::{CGEvent, CGEventFlags, CGEventTapLocation, CGKeyCode},
        event_source::{CGEventSource, CGEventSourceStateID},
    };
    use objc2::{rc::Retained, runtime::ProtocolObject};
    use objc2_app_kit::{NSPasteboard, NSPasteboardItem, NSPasteboardTypeString};
    use objc2_foundation::{NSArray, NSData, NSString};

    const V_KEY: CGKeyCode = 9;
    /// Lets the new clipboard contents reach other apps before ⌘V does.
    const SETTLE_DELAY: Duration = Duration::from_millis(40);
    /// How long V is held, since some apps miss an instant press.
    const KEY_HOLD: Duration = Duration::from_millis(15);
    /// Time the target app gets to read the clipboard before it is restored. Also
    /// leaves a moment to press ⌘V by hand if the app missed the paste.
    const RESTORE_DELAY: Duration = Duration::from_secs(2);

    type ClipboardItem = Vec<(String, Vec<u8>)>;

    /// The user's clipboard, waiting to replace a pasted transcript.
    struct PendingRestore {
        previous: Vec<ClipboardItem>,
        /// The clipboard's change count right after the transcript was written.
        written: isize,
    }

    static PENDING: Mutex<Option<PendingRestore>> = Mutex::new(None);

    pub fn copy(text: &str) -> Result<(), String> {
        let pasteboard = NSPasteboard::generalPasteboard();
        write_text(&pasteboard, text)
    }

    pub fn paste(text: &str, restore: bool) -> Result<(), String> {
        let pasteboard = NSPasteboard::generalPasteboard();
        let previous = restore.then(|| take_previous(&pasteboard, &PENDING));
        write_text(&pasteboard, text)?;
        let written = pasteboard.changeCount();
        thread::sleep(SETTLE_DELAY);
        post_command_v()?;

        if let Some(previous) = previous {
            *PENDING.lock().unwrap() = Some(PendingRestore { previous, written });
            thread::spawn(move || {
                thread::sleep(RESTORE_DELAY);
                restore_previous(&NSPasteboard::generalPasteboard(), &PENDING, written);
            });
        }
        Ok(())
    }

    /// What the user had on the clipboard. While an earlier transcript is still
    /// there, that is what it replaced, not the transcript itself.
    fn take_previous(
        pasteboard: &NSPasteboard,
        pending: &Mutex<Option<PendingRestore>>,
    ) -> Vec<ClipboardItem> {
        match pending.lock().unwrap().take() {
            Some(pending) if pasteboard.changeCount() == pending.written => pending.previous,
            _ => snapshot(pasteboard),
        }
    }

    /// Ends the restore that started with `written`, unless a newer paste took it over.
    fn restore_previous(
        pasteboard: &NSPasteboard,
        pending: &Mutex<Option<PendingRestore>>,
        written: isize,
    ) {
        let mut pending = pending.lock().unwrap();
        let Some(restore) = pending.take_if(|pending| pending.written == written) else {
            return;
        };
        // Leave the clipboard alone if anything else wrote to it meanwhile.
        if pasteboard.changeCount() == written {
            restore_snapshot(pasteboard, &restore.previous);
        }
    }

    fn write_text(pasteboard: &NSPasteboard, text: &str) -> Result<(), String> {
        pasteboard.clearContents();
        let written = pasteboard
            .setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString });
        if written {
            Ok(())
        } else {
            Err("could not write to the clipboard".into())
        }
    }

    fn snapshot(pasteboard: &NSPasteboard) -> Vec<ClipboardItem> {
        let Some(items) = pasteboard.pasteboardItems() else {
            return Vec::new();
        };
        items
            .iter()
            .map(|item| {
                item.types()
                    .iter()
                    .filter_map(|data_type| {
                        let data = item.dataForType(&data_type)?;
                        Some((data_type.to_string(), data.to_vec()))
                    })
                    .collect()
            })
            .collect()
    }

    fn restore_snapshot(pasteboard: &NSPasteboard, items: &[ClipboardItem]) {
        pasteboard.clearContents();
        if items.is_empty() {
            return;
        }
        let items: Vec<Retained<ProtocolObject<dyn objc2_app_kit::NSPasteboardWriting>>> = items
            .iter()
            .map(|entries| {
                let item = NSPasteboardItem::new();
                for (data_type, bytes) in entries {
                    item.setData_forType(
                        &NSData::with_bytes(bytes),
                        &NSString::from_str(data_type),
                    );
                }
                ProtocolObject::from_retained(item)
            })
            .collect();
        pasteboard.writeObjects(&NSArray::from_retained_slice(&items));
    }

    fn post_command_v() -> Result<(), String> {
        // A private source keeps keys the user still holds out of the shortcut.
        let source = CGEventSource::new(CGEventSourceStateID::Private)
            .map_err(|()| "could not create a keyboard event source".to_owned())?;
        for key_down in [true, false] {
            let event = CGEvent::new_keyboard_event(source.clone(), V_KEY, key_down)
                .map_err(|()| "could not create a keyboard event".to_owned())?;
            event.set_flags(CGEventFlags::CGEventFlagCommand);
            event.post(CGEventTapLocation::HID);
            if key_down {
                thread::sleep(KEY_HOLD);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A pasteboard of its own, so tests never touch the user's clipboard.
        struct TestPasteboard(Retained<NSPasteboard>);

        impl TestPasteboard {
            fn with(text: &str) -> Self {
                let pasteboard = Self(NSPasteboard::pasteboardWithUniqueName());
                write_text(&pasteboard.0, text).unwrap();
                pasteboard
            }

            fn text(&self) -> Option<String> {
                self.0
                    .stringForType(unsafe { NSPasteboardTypeString })
                    .map(|text| text.to_string())
            }

            /// Puts `text` on the pasteboard the way `paste` does.
            fn paste(&self, pending: &Mutex<Option<PendingRestore>>, text: &str) -> isize {
                let previous = take_previous(&self.0, pending);
                write_text(&self.0, text).unwrap();
                let written = self.0.changeCount();
                *pending.lock().unwrap() = Some(PendingRestore { previous, written });
                written
            }
        }

        impl Drop for TestPasteboard {
            fn drop(&mut self) {
                // Not covered by objc2-app-kit; without it the pasteboard outlives the test.
                let _: () = unsafe { objc2::msg_send![&*self.0, releaseGlobally] };
            }
        }

        #[test]
        fn restores_what_the_user_had_copied() {
            let pending = Mutex::new(None);
            let pasteboard = TestPasteboard::with("mine");
            let written = pasteboard.paste(&pending, "transcript");
            assert_eq!(pasteboard.text().as_deref(), Some("transcript"));

            restore_previous(&pasteboard.0, &pending, written);
            assert_eq!(pasteboard.text().as_deref(), Some("mine"));
        }

        #[test]
        fn a_second_paste_keeps_the_users_clipboard() {
            let pending = Mutex::new(None);
            let pasteboard = TestPasteboard::with("mine");
            let first = pasteboard.paste(&pending, "first");
            let second = pasteboard.paste(&pending, "second");

            // The first timer must not cut the second paste short.
            restore_previous(&pasteboard.0, &pending, first);
            assert_eq!(pasteboard.text().as_deref(), Some("second"));
            restore_previous(&pasteboard.0, &pending, second);
            assert_eq!(pasteboard.text().as_deref(), Some("mine"));
        }

        #[test]
        fn keeps_what_was_copied_after_the_paste() {
            let pending = Mutex::new(None);
            let pasteboard = TestPasteboard::with("mine");
            let written = pasteboard.paste(&pending, "transcript");
            write_text(&pasteboard.0, "copied later").unwrap();

            restore_previous(&pasteboard.0, &pending, written);
            assert_eq!(pasteboard.text().as_deref(), Some("copied later"));

            let written = pasteboard.paste(&pending, "next");
            restore_previous(&pasteboard.0, &pending, written);
            assert_eq!(pasteboard.text().as_deref(), Some("copied later"));
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    pub fn copy(_text: &str) -> Result<(), String> {
        Err("clipboard access is only available on macOS".into())
    }

    pub fn paste(_text: &str, _restore: bool) -> Result<(), String> {
        Err("pasting is only available on macOS".into())
    }
}
