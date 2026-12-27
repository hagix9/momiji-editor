// SPDX-License-Identifier: Apache-2.0

//! Phase 9-2: the icon and the version information of the Windows executable. Written here as a
//! resource file from the icon the macOS version uses, so that no resource compiler and no
//! second copy of the icon is needed. Other systems build nothing here.

use std::path::Path;

const ICON: &str = "../../assets/branding/momiji-icon.icns";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={ICON}");
    let is = |key: &str, value: &str| std::env::var(key).is_ok_and(|v| v == value);
    if !is("CARGO_CFG_TARGET_OS", "windows") || !is("CARGO_CFG_TARGET_ENV", "msvc") {
        return;
    }
    let version = std::env::var("CARGO_PKG_VERSION").expect("cargo sets the version");
    let icon = std::fs::read(ICON).expect("the icon");
    let images = icon_images(&icon);
    let mut file = resource(0, 0, &[]); // A 32-bit resource file starts with an empty entry.
    let mut group = [0u16, 1, images.len() as u16]
        .map(u16::to_le_bytes)
        .concat();
    for (id, (size, image)) in (1u16..).zip(&images) {
        file.extend(resource(3, id, image)); // RT_ICON
        let side = u8::try_from(*size).unwrap_or(0); // 0 stands for 256.
        group.extend([side, side, 0, 0, 1, 0, 32, 0]);
        group.extend((image.len() as u32).to_le_bytes());
        group.extend(id.to_le_bytes());
    }
    file.extend(resource(14, 1, &group)); // RT_GROUP_ICON; GPUI uses number 1 for the window.
    file.extend(resource(16, 1, &version_info(&version))); // RT_VERSION
    let out = Path::new(&std::env::var("OUT_DIR").expect("cargo sets it")).join("momiji.res");
    std::fs::write(&out, file).expect("the resource file");
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

/// One entry of a resource file: type and name are numbers.
fn resource(kind: u16, name: u16, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(32u32.to_le_bytes());
    for number in [0xFFFF, kind, 0xFFFF, name] {
        out.extend(number.to_le_bytes());
    }
    let (memory, language) = if kind == 0 {
        (0u16, 0u16)
    } else {
        (0x1030, 0x0411)
    };
    out.extend(0u32.to_le_bytes());
    out.extend(memory.to_le_bytes());
    out.extend(language.to_le_bytes());
    out.extend([0; 8]);
    out.extend(data);
    out.resize(out.len().next_multiple_of(4), 0);
    out
}

/// The PNG images of up to 256 pixels in an `.icns` file, one of each size.
fn icon_images(icns: &[u8]) -> Vec<(u32, &[u8])> {
    let number = |at: usize| u32::from_be_bytes(icns[at..at + 4].try_into().expect("4 bytes"));
    let mut images: Vec<(u32, &[u8])> = Vec::new();
    let mut at = 8;
    while at + 8 <= icns.len() {
        let length = number(at + 4) as usize;
        let image = &icns[at + 8..at + length];
        if image.starts_with(b"\x89PNG\r\n\x1a\n") {
            let size = number(at + 8 + 16);
            if size <= 256 && images.iter().all(|(other, _)| *other != size) {
                images.push((size, image));
            }
        }
        at += length;
    }
    assert!(
        images.iter().any(|(size, _)| *size == 256),
        "no 256 pixel icon"
    );
    images.sort_by_key(|(size, _)| *size);
    images
}

fn wide(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// A block of the version information: length, value length, kind, name, value, inner blocks.
fn block(name: &str, text: bool, value: &[u8], inner: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![0; 2];
    let length = if text { value.len() / 2 } else { value.len() };
    out.extend((length as u16).to_le_bytes());
    out.extend(u16::from(text).to_le_bytes());
    out.extend(wide(name));
    out.resize(out.len().next_multiple_of(4), 0);
    out.extend(value);
    for block in inner {
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend(block);
    }
    let length = out.len() as u16;
    out[..2].copy_from_slice(&length.to_le_bytes());
    out
}

fn version_info(version: &str) -> Vec<u8> {
    let mut parts = version
        .split(['.', '-', '+'])
        .map(|p| p.parse::<u32>().unwrap_or(0));
    let mut part = || parts.next().unwrap_or(0);
    let (high, low) = (part() << 16 | part(), part() << 16);
    let fixed = [
        0xFEEF_04BD,
        0x0001_0000,
        high,
        low,
        high,
        low,
        0x3F,
        0,
        0x0004_0004,
        1,
        0,
        0,
        0,
    ]
    .map(u32::to_le_bytes)
    .concat();
    let strings: Vec<_> = [
        ("CompanyName", "Momiji Editor contributors"),
        ("FileDescription", "Momiji Editor"),
        ("FileVersion", version),
        ("InternalName", "momiji"),
        ("LegalCopyright", "Apache License 2.0"),
        ("OriginalFilename", "momiji.exe"),
        ("ProductName", "Momiji Editor"),
        ("ProductVersion", version),
    ]
    .iter()
    .map(|(name, value)| block(name, true, &wide(value), &[]))
    .collect();
    let table = block("041104b0", true, &[], &strings);
    let translation = block("Translation", false, &[0x11, 0x04, 0xB0, 0x04], &[]);
    block(
        "VS_VERSION_INFO",
        false,
        &fixed,
        &[
            block("StringFileInfo", true, &[], &[table]),
            block("VarFileInfo", true, &[], &[translation]),
        ],
    )
}
