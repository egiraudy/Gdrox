// Mutation gaps in `naming.rs` and `stubs.rs` (#239): how Drive names become local names,
// how long names are cut with a disambiguating suffix, and how Google Workspace stubs are named
// and linked.

use gdrox_core::naming::{sanitize_drive_name, short_id_hash, truncate_with_suffix};
use gdrox_core::stubs::strip_stub_extension;
use gdrox_core::{FileId, StubKind, VolumeRules};

fn id(s: &str) -> FileId {
    FileId(s.to_string())
}

fn mac() -> VolumeRules {
    VolumeRules::macos_apfs_default()
}

fn windows_like() -> VolumeRules {
    VolumeRules {
        disallow_windows_reserved: true,
        slash_maps_to_colon: false,
        ..VolumeRules::macos_apfs_default()
    }
}

#[test]
fn control_characters_become_underscores_on_every_volume() {
    for rules in [mac(), windows_like()] {
        assert_eq!(
            sanitize_drive_name("a\tb\u{7f}c\u{0}", None, &id("f"), &rules),
            "a_b_c_"
        );
    }
}

#[test]
fn windows_reserved_characters_are_replaced_only_where_the_volume_forbids_them() {
    assert_eq!(
        sanitize_drive_name("a<b>c?d*e|f\"g\\h", None, &id("f"), &mac()),
        "a<b>c?d*e|f\"g\\h"
    );
    assert_eq!(
        sanitize_drive_name("a<b>c?d*e|f\"g\\h", None, &id("f"), &windows_like()),
        "a_b_c_d_e_f_g_h"
    );
}

#[test]
fn trailing_spaces_and_dots_are_kept_on_macos_and_replaced_on_windows() {
    assert_eq!(
        sanitize_drive_name("report. ", None, &id("f"), &mac()),
        "report. "
    );
    assert_eq!(
        sanitize_drive_name("report. ", None, &id("f"), &windows_like()),
        "report__"
    );
    assert_eq!(
        sanitize_drive_name("report", None, &id("f"), &windows_like()),
        "report"
    );
}

#[test]
fn empty_and_dot_names_become_an_underscore() {
    for name in ["", ".", ".."] {
        assert_eq!(
            sanitize_drive_name(name, None, &id("f"), &mac()),
            "_",
            "{name:?}"
        );
    }
    // Names that merely contain dots are kept.
    assert_eq!(sanitize_drive_name("...a", None, &id("f"), &mac()), "...a");
    assert_eq!(sanitize_drive_name(".a", None, &id("f"), &mac()), ".a");
}

#[test]
fn a_name_exactly_at_the_byte_limit_is_not_cut() {
    let rules = VolumeRules {
        max_name_bytes: 16,
        ..mac()
    };
    assert_eq!(
        sanitize_drive_name("abcdefghijkl.txt", None, &id("abc"), &rules),
        "abcdefghijkl.txt"
    );
    // One byte over: cut, with the file ID's short hash before the extension.
    assert_eq!(
        sanitize_drive_name("abcdefghijklm.txt", None, &id("abc"), &rules),
        "abcde (ba78).txt"
    );
}

#[test]
fn short_id_hash_is_the_start_of_the_ids_sha256() {
    // SHA-256("abc") = ba7816bf8f01cfea…
    assert_eq!(short_id_hash(&id("abc"), 4), "ba78");
    assert_eq!(short_id_hash(&id("abc"), 5), "ba781");
    assert_eq!(short_id_hash(&id("abc"), 8), "ba7816bf");
    assert_ne!(short_id_hash(&id("abd"), 8), short_id_hash(&id("abc"), 8));
}

#[test]
fn a_cut_name_keeps_its_extension_after_the_suffix() {
    assert_eq!(
        truncate_with_suffix("abcdefghij.txt", " (x)", 12),
        "abcd (x).txt"
    );
}

#[test]
fn dotfiles_trailing_dots_and_long_tails_are_not_extensions() {
    // A leading dot is a dotfile, not an extension.
    assert_eq!(
        truncate_with_suffix(".abcdefgh", " (x)", 20),
        ".abcdefgh (x)"
    );
    // A trailing dot has nothing after it.
    assert_eq!(truncate_with_suffix("abc.", " (x)", 20), "abc. (x)");
    // A tail of 16 bytes counting the dot is an extension; 17 is not.
    let ext16 = format!(".{}", "e".repeat(15));
    assert_eq!(
        truncate_with_suffix(&format!("ab{ext16}"), " (x)", 40),
        format!("ab (x){ext16}")
    );
    let tail21 = format!(".{}", "e".repeat(20));
    assert_eq!(
        truncate_with_suffix(&format!("abcd{tail21}"), " (x)", 40),
        format!("abcd{tail21} (x)")
    );
}

#[test]
fn cutting_never_splits_a_multibyte_character() {
    // Each "é" is two bytes, so a 3-byte budget keeps one of them.
    assert_eq!(truncate_with_suffix("ééééé.txt", " (x)", 11), "é (x).txt");
    assert_eq!(truncate_with_suffix("ééééé.txt", " (x)", 12), "éé (x).txt");
}

#[test]
fn every_workspace_mime_type_has_its_own_stub_kind() {
    let cases = [
        ("application/vnd.google-apps.drawing", StubKind::Drawing),
        ("application/vnd.google-apps.form", StubKind::Form),
        ("application/vnd.google-apps.site", StubKind::Site),
        ("application/vnd.google-apps.map", StubKind::Map),
    ];
    for (mime, kind) in cases {
        assert_eq!(StubKind::from_mime_type(mime), Some(kind), "{mime}");
    }
}

#[test]
fn stub_open_url_carries_account_and_resource_key_hints() {
    assert_eq!(
        StubKind::Document.open_url_with_hints(&id("D1"), None, Some("a@b.c"), Some("rk-1")),
        "https://docs.google.com/document/d/D1/edit?authuser=a%40b.c&resourcekey=rk-1"
    );
    assert_eq!(
        StubKind::Document.open_url_with_hints(&id("D1"), None, None, None),
        "https://docs.google.com/document/d/D1/edit"
    );
}

#[test]
fn only_the_stub_kinds_own_extension_is_stripped() {
    assert_eq!(
        strip_stub_extension("Notes.GDOC", StubKind::Document),
        "Notes"
    );
    assert_eq!(
        strip_stub_extension("Notes.txt1", StubKind::Document),
        "Notes.txt1"
    );
    assert_eq!(
        strip_stub_extension("Notes.gsheet", StubKind::Document),
        "Notes.gsheet"
    );
    // The cut would land inside "é": not the extension, so nothing is stripped.
    assert_eq!(strip_stub_extension("ééé", StubKind::Document), "ééé");
}
