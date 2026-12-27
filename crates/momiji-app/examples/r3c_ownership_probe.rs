// SPDX-License-Identifier: Apache-2.0

//! Phase 8-6-2B-R3C ownership probe (example, never linked into the product).
//!
//! Demonstrates safe-Rust ownership moves that let one allocation serve both the original
//! bytes and the decoded UTF-8 text:
//! - `Vec<u8> -> String` via `String::from_utf8` (fallible, original recoverable);
//! - `String -> Arc<String>` and `Vec<u8> -> Arc<Vec<u8>>` (no content copy);
//! - `Arc<String>` viewed as `&[u8]` via `as_bytes()` (no second allocation).
//!
//! Pointer/length/capacity checks use safe APIs only.

fn main() {
    let input = "日本語😀abcdef".as_bytes().to_vec();
    let ptr = input.as_ptr();
    let len = input.len();
    let cap = input.capacity();
    println!("vec_ptr={ptr:p} len={len} cap={cap}");

    // Fallible ownership move: the original bytes are returned in the error.
    let text = match String::from_utf8(input) {
        Ok(t) => t,
        Err(err) => {
            let raw = err.into_bytes();
            println!("utf8_invalid_len={} (original bytes recovered)", raw.len());
            return;
        }
    };
    println!(
        "string_ptr={:p} len={} cap={}",
        text.as_ptr(),
        text.len(),
        text.capacity()
    );

    // Shared ownership: only the Arc header is allocated, content is not copied.
    let shared: std::sync::Arc<String> = std::sync::Arc::new(text);
    let clone = std::sync::Arc::clone(&shared);
    println!(
        "arc_ptr={:p} clone_ptr={:p} same={} strong={}",
        std::sync::Arc::as_ptr(&shared),
        std::sync::Arc::as_ptr(&clone),
        std::sync::Arc::ptr_eq(&shared, &clone),
        std::sync::Arc::strong_count(&shared)
    );

    let bytes: &[u8] = shared.as_bytes();
    println!("text_as_bytes_ptr={:p} len={}", bytes.as_ptr(), bytes.len());
    println!(
        "original_bytes_match={}",
        bytes == "日本語😀abcdef".as_bytes()
    );

    drop(clone);
    println!(
        "strong_after_drop={}",
        std::sync::Arc::strong_count(&shared)
    );
    drop(shared);

    let binary = vec![0xFFu8, 0xFE, 0x00, 0x80];
    let arc_bin: std::sync::Arc<Vec<u8>> = std::sync::Arc::new(binary);
    let arc_bin2 = std::sync::Arc::clone(&arc_bin);
    println!(
        "binary_arc_same={} strong={}",
        std::sync::Arc::ptr_eq(&arc_bin, &arc_bin2),
        std::sync::Arc::strong_count(&arc_bin)
    );
    drop(arc_bin2);
    drop(arc_bin);
    println!("ownership_test=PASS");
}
