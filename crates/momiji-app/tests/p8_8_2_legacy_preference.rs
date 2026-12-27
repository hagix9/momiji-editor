// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-2 Stage F: the Shift_JIS / CP932 preference. This binary is the only one
//! that changes the process-wide preference, and it has a single test, so no other test
//! can observe the change.

use std::sync::atomic::{AtomicU64, Ordering};

use momiji_app::{App, Mode, OpenDocument};
use momiji_storage::{Encoding, encode, preferred_legacy_japanese, set_preferred_legacy_japanese};

#[test]
fn the_preference_decides_only_new_opens_without_an_explicit_encoding() {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "momiji-p882-pref-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("doc.txt");
    // Odd length: an even-length text that BOM-less UTF-16 also reads stays a choice
    // for the user (IA-01), so the fixture must not be readable as UTF-16.
    let text = "設定で切り替える文書a\r\n";
    let bytes = encode(text, Encoding::ShiftJis, false, None).unwrap();
    assert!(
        !bytes.len().is_multiple_of(2),
        "the fixture must have an odd length"
    );
    std::fs::write(&path, bytes).unwrap();
    let open = |explicit: Option<Encoding>| {
        let mut app = App::new();
        let document = app
            .attach_opened(OpenDocument::load(&path, explicit).unwrap())
            .unwrap();
        let view = app.add_view(document, Mode::Text).unwrap();
        let info = app.file_info(view).unwrap();
        let state = app.view_state(view).unwrap();
        (info.encoding, state.read_only)
    };
    assert_eq!(preferred_legacy_japanese(), Encoding::Cp932, "default");
    assert_eq!(open(None), (Encoding::Cp932, false));
    set_preferred_legacy_japanese(Encoding::ShiftJis);
    assert_eq!(preferred_legacy_japanese(), Encoding::ShiftJis);
    assert_eq!(open(None), (Encoding::ShiftJis, false));
    // An explicit encoding is not overridden by the preference.
    assert_eq!(open(Some(Encoding::Cp932)), (Encoding::Cp932, false));
    // Other encodings are not accepted as a preference.
    set_preferred_legacy_japanese(Encoding::EucJp);
    assert_eq!(preferred_legacy_japanese(), Encoding::ShiftJis);
    set_preferred_legacy_japanese(Encoding::Cp932);
    assert_eq!(open(None), (Encoding::Cp932, false));
    let _ = std::fs::remove_dir_all(&dir);
}
