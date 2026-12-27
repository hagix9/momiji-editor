use momiji_core::BytePos;
use std::{fmt, io, ops::Range, sync::Arc};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Encoding {
    Ascii,
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    ShiftJis,
    Cp932,
    EucJp,
    Iso2022Jp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DetectionReason {
    ByteOrderMark,
    CompatibleAscii,
    EscapeSequence,
    Utf16BytePattern,
    StrictDecoding,
    NoStrictCandidate,
    /// Phase 8-8-1 (DEF-2): valid non-ASCII UTF-8 without NUL bytes whose only
    /// other strict readings are BOM-less UTF-16. UTF-16 text without a BOM
    /// carries NUL bytes as soon as it contains any ASCII character (space,
    /// digit, newline), so UTF-8 is suggested and the UTF-16 readings stay
    /// listed as alternatives for explicit reinterpretation.
    Utf8Structure,
    /// Phase 8-8-2: of the legacy Japanese encodings only Shift_JIS or only CP932
    /// reads the bytes, with no NUL bytes and no UTF-16 byte pattern (the other strict
    /// readings are BOM-less UTF-16 only). The one that reads them is suggested.
    LegacyJapaneseStructure,
    /// Phase 8-8-2: both Shift_JIS and CP932 read the bytes and decode the whole
    /// document to identical text (otherwise as `LegacyJapaneseStructure`). The
    /// preferred one (default CP932) is suggested.
    LegacyJapaneseEquivalent,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Detection {
    /// Suggested display encoding. Compare the candidates before editing ambiguous legacy data.
    pub suggested: Encoding,
    pub candidates: Vec<Encoding>,
    pub reason: DetectionReason,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LineEnding {
    Lf,
    CrLf,
    Cr,
}

impl LineEnding {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
            Self::Cr => "\r",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LineEndings {
    pub lf: usize,
    pub crlf: usize,
    pub cr: usize,
}

impl LineEndings {
    pub fn count(text: &str) -> Self {
        Self::count_chunks(std::iter::once(text))
    }

    /// Counts line endings across chunk boundaries without copying the text.
    pub fn count_chunks<'a>(chunks: impl IntoIterator<Item = &'a str>) -> Self {
        let mut counts = Self::default();
        let mut bytes = chunks.into_iter().flat_map(str::bytes).peekable();
        while let Some(byte) = bytes.next() {
            match byte {
                b'\r' if bytes.peek() == Some(&b'\n') => {
                    bytes.next();
                    counts.crlf += 1;
                }
                b'\r' => counts.cr += 1,
                b'\n' => counts.lf += 1,
                _ => {}
            }
        }
        counts
    }

    pub fn is_mixed(self) -> bool {
        [self.lf, self.crlf, self.cr]
            .into_iter()
            .filter(|&count| count != 0)
            .count()
            > 1
    }
}

/// Counts line endings over raw bytes. Valid for UTF-8/ASCII bodies because CR/LF bytes
/// never occur inside multi-byte UTF-8 sequences.
fn count_line_endings_bytes(body: &[u8]) -> LineEndings {
    let mut counts = LineEndings::default();
    let mut bytes = body.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        match byte {
            b'\r' if bytes.peek() == Some(&b'\n') => {
                bytes.next();
                counts.crlf += 1;
            }
            b'\r' => counts.cr += 1,
            b'\n' => counts.lf += 1,
            _ => {}
        }
    }
    counts
}

fn source_text_cow(source: &Source) -> std::borrow::Cow<'_, str> {
    match &source.text {
        TextData::Shared(range) => std::borrow::Cow::Borrowed(
            &source
                .original
                .as_valid_utf8()
                .expect("shared text is UTF-8")[range.clone()],
        ),
        TextData::Owned(text) => std::borrow::Cow::Borrowed(text.as_str()),
        TextData::Lazy { text_len } => std::borrow::Cow::Owned(materialize_text(
            &source.original,
            source.encoding,
            source.bom_len,
            *text_len,
        )),
    }
}

/// Materializes the decoded text for a `Lazy` source (R6 cycle 2). This is the exact same
/// decoding the eager path performed at load time, deferred to first use and freed by the
/// caller afterwards. Capacity is reserved exactly (`text_len` was computed at decode).
fn materialize_text(
    original: &OriginalBytes,
    encoding: Encoding,
    bom_len: usize,
    text_len: usize,
) -> String {
    let raw = original.as_slice();
    let body = &raw[bom_len..];
    match encoding {
        Encoding::Utf8 | Encoding::Utf8Bom => {
            let mut out = String::new();
            out.reserve_exact(text_len);
            for chunk in body.utf8_chunks() {
                out.push_str(chunk.valid());
                if !chunk.invalid().is_empty() {
                    out.push('\u{fffd}');
                }
            }
            out
        }
        _ => {
            let mut text = String::new();
            text.reserve_exact(text_len);
            let mut offset = bom_len;
            let mut state = IsoState::Ascii;
            while offset < raw.len() {
                match decode_unit(&raw[offset..], encoding, state) {
                    Some(unit) => {
                        offset += unit.width;
                        state = unit.state;
                        if let Some(character) = unit.character {
                            text.push(character);
                        }
                    }
                    None => {
                        offset += if matches!(encoding, Encoding::Utf16Le | Encoding::Utf16Be) {
                            raw.len().saturating_sub(offset).min(2)
                        } else {
                            1
                        };
                        text.push('\u{fffd}');
                    }
                }
            }
            text
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CodecError {
    InvalidSource {
        encoding: Encoding,
        byte: usize,
    },
    Unrepresentable {
        encoding: Encoding,
        byte: usize,
        character: char,
    },
    InvalidRange(Range<usize>),
    OverlappingEdits,
    IncompatibleState {
        byte: usize,
    },
    EncodingNeedsSelection,
    /// Phase 8-8-1: the character can be written in `encoding`, but reading the
    /// written bytes back gives a different character (for example a mapping
    /// that differs between Shift_JIS and CP932). Saving would change the text.
    RoundTripMismatch {
        encoding: Encoding,
        byte: usize,
        character: char,
        decoded: Option<char>,
    },
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSource { encoding, byte } => {
                write!(f, "invalid {encoding:?} source at byte {byte}")
            }
            Self::Unrepresentable {
                encoding,
                byte,
                character,
            } => {
                write!(
                    f,
                    "{encoding:?} cannot encode U+{:04X} at byte {byte}",
                    *character as u32
                )
            }
            Self::InvalidRange(range) => write!(f, "invalid edit range {range:?}"),
            Self::OverlappingEdits => f.write_str("overlapping edits require normalization"),
            Self::IncompatibleState { byte } => {
                write!(
                    f,
                    "encoding state cannot preserve original bytes at offset {byte}"
                )
            }
            Self::EncodingNeedsSelection => f.write_str("select an encoding before editing"),
            Self::RoundTripMismatch {
                encoding,
                byte,
                character,
                decoded,
            } => {
                write!(
                    f,
                    "{encoding:?} would change U+{:04X} at byte {byte} into {}",
                    *character as u32,
                    decoded.map_or_else(|| "nothing".to_owned(), |c| format!("U+{:04X}", c as u32))
                )
            }
        }
    }
}

impl std::error::Error for CodecError {}

const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";
const UTF16_LE_BOM: &[u8] = b"\xff\xfe";
const UTF16_BE_BOM: &[u8] = b"\xfe\xff";

pub fn detect(bytes: &[u8]) -> Detection {
    let matching = [
        (UTF8_BOM, Encoding::Utf8Bom),
        (UTF16_LE_BOM, Encoding::Utf16Le),
        (UTF16_BE_BOM, Encoding::Utf16Be),
    ];
    for (bom, encoding) in matching {
        if bytes.starts_with(bom) {
            return Detection {
                suggested: encoding,
                candidates: vec![encoding],
                reason: DetectionReason::ByteOrderMark,
            };
        }
    }
    if bytes.contains(&0x1b)
        && bytes.windows(3).any(|token| escape_state(token).is_some())
        && valid(bytes, Encoding::Iso2022Jp)
    {
        return Detection {
            suggested: Encoding::Iso2022Jp,
            candidates: vec![Encoding::Iso2022Jp, Encoding::Ascii, Encoding::Utf8],
            reason: DetectionReason::EscapeSequence,
        };
    }
    if bytes.is_ascii() && !bytes.contains(&0) {
        let mut candidates = vec![
            Encoding::Utf8,
            Encoding::Ascii,
            Encoding::ShiftJis,
            Encoding::Cp932,
            Encoding::EucJp,
            Encoding::Iso2022Jp,
        ];
        if bytes.len().is_multiple_of(2) && !bytes.is_empty() {
            candidates.extend([Encoding::Utf16Le, Encoding::Utf16Be]);
        }
        return Detection {
            suggested: Encoding::Utf8,
            candidates,
            reason: DetectionReason::CompatibleAscii,
        };
    }
    let mut candidates = [
        Encoding::Utf8,
        Encoding::ShiftJis,
        Encoding::Cp932,
        Encoding::EucJp,
        Encoding::Utf16Le,
        Encoding::Utf16Be,
    ]
    .into_iter()
    .filter(|&encoding| valid(bytes, encoding))
    .collect::<Vec<_>>();
    let patterned = utf16_byte_pattern(bytes);
    // Phase 8-8-1 (DEF-2): valid non-ASCII UTF-8 without NUL bytes whose only
    // other strict readings are BOM-less UTF-16 is UTF-8. BOM-less UTF-16
    // text has a NUL byte for every ASCII character; a byte stream that is
    // valid multi-byte UTF-8 and has none is not plausibly UTF-16. Legacy
    // Japanese encodings that also accept the bytes keep the choice open.
    if patterned.is_none()
        && candidates.first() == Some(&Encoding::Utf8)
        && !bytes.contains(&0)
        && candidates
            .iter()
            .all(|c| matches!(c, Encoding::Utf8 | Encoding::Utf16Le | Encoding::Utf16Be))
    {
        return Detection {
            suggested: Encoding::Utf8,
            reason: if candidates.len() > 1 {
                DetectionReason::Utf8Structure
            } else {
                DetectionReason::StrictDecoding
            },
            candidates,
        };
    }
    let reason = if let Some(index) = candidates
        .iter()
        .position(|candidate| Some(*candidate) == patterned)
    {
        candidates.swap(0, index);
        DetectionReason::Utf16BytePattern
    } else if candidates.is_empty() {
        DetectionReason::NoStrictCandidate
    } else {
        DetectionReason::StrictDecoding
    };
    Detection {
        suggested: candidates.first().copied().unwrap_or(Encoding::Utf8),
        reason,
        candidates,
    }
}

/// Phase 8-8-2: the preferred encoding when Shift_JIS and CP932 read a whole document
/// identically. 0 = CP932 (default), 1 = Shift_JIS. Set by the app from its settings.
static PREFERRED_LEGACY_JAPANESE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Phase 8-8-2: sets the preferred encoding for documents that Shift_JIS and CP932
/// decode identically. Only `ShiftJis` and `Cp932` are accepted; others are ignored.
pub fn set_preferred_legacy_japanese(encoding: Encoding) {
    let value = match encoding {
        Encoding::Cp932 => 0,
        Encoding::ShiftJis => 1,
        _ => return,
    };
    PREFERRED_LEGACY_JAPANESE.store(value, std::sync::atomic::Ordering::Relaxed);
}

/// Phase 8-8-2: the current preferred encoding (see `set_preferred_legacy_japanese`).
pub fn preferred_legacy_japanese() -> Encoding {
    match PREFERRED_LEGACY_JAPANESE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => Encoding::ShiftJis,
        _ => Encoding::Cp932,
    }
}

/// Phase 8-8-2: `detect` for a whole document, with the Shift_JIS / CP932 rule.
///
/// When the strict readings are only Shift_JIS and/or CP932 plus BOM-less UTF-16, the
/// bytes contain no NUL and show no UTF-16 byte pattern (BOM-less UTF-16 text has a NUL
/// for every ASCII character), the UTF-16 readings are not plausible:
/// - only one of Shift_JIS / CP932 reads the bytes: that one is suggested;
/// - both read them and every unit of the **whole input** decodes to the same character:
///   `preferred` (Shift_JIS or CP932) is suggested;
/// - both read them but some unit decodes differently: unchanged (the user chooses).
///
/// UTF-8 or EUC-JP readings keep the choice open. All candidates stay listed, so an
/// explicit reinterpretation is still possible. Call it with the whole document only;
/// sample-based callers use `detect`, which does not apply this rule.
pub fn detect_with_preference(bytes: &[u8], preferred: Encoding) -> Detection {
    let mut detection = detect(bytes);
    if detection.reason != DetectionReason::StrictDecoding
        || bytes.contains(&0)
        || utf16_byte_pattern(bytes).is_some()
        || !detection.candidates.iter().all(|c| {
            matches!(
                c,
                Encoding::ShiftJis | Encoding::Cp932 | Encoding::Utf16Le | Encoding::Utf16Be
            )
        })
    {
        return detection;
    }
    // A BOM-less UTF-16 reading that is still strictly valid is a real possibility:
    // the bytes alone cannot rule it out (a NUL-free UTF-16 text may mix any scripts and
    // symbols, and "上" U+4E0A is `4E 0A`, so line-break bytes prove nothing either). In
    // that case nothing is decided and the user keeps choosing, as before Phase 8-8-2.
    // The suggestion still follows the Shift_JIS / CP932 rule below, so that two copies
    // of one text get the same suggested encoding whether or not they are decided (folder
    // comparison compares the encodings first). Ordinary documents of a few hundred bytes
    // or more are almost never valid UTF-16 as well (independent audit IA-01).
    let utf16_possible = detection
        .candidates
        .iter()
        .any(|c| matches!(c, Encoding::Utf16Le | Encoding::Utf16Be));
    let sjis = detection.candidates.contains(&Encoding::ShiftJis);
    let cp932 = detection.candidates.contains(&Encoding::Cp932);
    let (chosen, reason) = match (sjis, cp932) {
        (true, true) if legacy_japanese_equivalent(bytes) => {
            let preferred = if preferred == Encoding::ShiftJis {
                Encoding::ShiftJis
            } else {
                Encoding::Cp932
            };
            (preferred, DetectionReason::LegacyJapaneseEquivalent)
        }
        (true, false) => (Encoding::ShiftJis, DetectionReason::LegacyJapaneseStructure),
        (false, true) => (Encoding::Cp932, DetectionReason::LegacyJapaneseStructure),
        _ => return detection,
    };
    if let Some(index) = detection.candidates.iter().position(|&c| c == chosen) {
        detection.candidates.remove(index);
    }
    detection.candidates.insert(0, chosen);
    detection.suggested = chosen;
    if !utf16_possible {
        detection.reason = reason;
    }
    detection
}

/// Phase 8-8-2: whether Shift_JIS and CP932 decode every unit of `bytes` to the same
/// character. Called only when both read `bytes` strictly, so every unit is ASCII, a
/// halfwidth katakana byte or a JIS X 0208 double-byte code that both accept. Those
/// decode identically in both, except at the `JIS_DIFFERENCES` code points (Shift_JIS
/// uses the JIS mapping, CP932 the Windows one), so one byte scan for those six codes
/// decides it: no decoding, no allocation. The test
/// `fast_equivalence_matches_unit_by_unit_decoding` checks this against decoding every
/// double-byte code with both decoders. Any byte the scan does not expect makes it
/// answer `false` (the caller then keeps asking the user).
fn legacy_japanese_equivalent(bytes: &[u8]) -> bool {
    let mut at = 0;
    while at < bytes.len() {
        let first = bytes[at];
        if first < 0x80 || (0xa1..=0xdf).contains(&first) {
            at += 1;
            continue;
        }
        if !matches!(first, 0x81..=0x9f | 0xe0..=0xfc) {
            return false;
        }
        let Some(&second) = bytes.get(at + 1) else {
            return false;
        };
        if !matches!(second, 0x40..=0x7e | 0x80..=0xfc) {
            return false;
        }
        if JIS_DIFFERENCES
            .iter()
            .any(|(at, _)| *at == sjis_kuten(first, second))
        {
            return false;
        }
        at += 2;
    }
    true
}

/// JIS kuten (1-based row and column) of a Shift_JIS double-byte code.
fn sjis_kuten(first: u8, second: u8) -> (u8, u8) {
    let offset = if first < 0xa0 { 0x81 } else { 0xc1 };
    let first_row = (first - offset) * 2 + 1;
    match second {
        0x40..=0x7e => (first_row, second - 0x3f),
        0x80..=0x9e => (first_row, second - 0x40),
        _ => (first_row + 1, second - 0x9e),
    }
}

fn utf16_byte_pattern(bytes: &[u8]) -> Option<Encoding> {
    let (words, _) = bytes.as_chunks::<2>();
    let sample = &words[..words.len().min(1024)];
    let count = sample.len();
    let even = sample.iter().filter(|word| word[0] == 0).count();
    let odd = sample.iter().filter(|word| word[1] == 0).count();
    if odd >= 2 && odd * 3 >= count && even == 0 {
        Some(Encoding::Utf16Le)
    } else if even >= 2 && even * 3 >= count && odd == 0 {
        Some(Encoding::Utf16Be)
    } else {
        None
    }
}

fn valid(bytes: &[u8], encoding: Encoding) -> bool {
    if encoding == Encoding::Utf8 {
        return std::str::from_utf8(bytes).is_ok();
    }
    let mut raw = 0;
    let mut state = IsoState::Ascii;
    while raw < bytes.len() {
        let Some(unit) = decode_unit(&bytes[raw..], encoding, state) else {
            return false;
        };
        raw += unit.width;
        state = unit.state;
    }
    true
}

/// A UTF-8 original range and replacement from one immutable pre-edit revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextEdit<'a> {
    pub range: Range<BytePos>,
    pub replacement: &'a str,
}

/// Owned original-file bytes with a single allocation shared by the raw-byte view and,
/// when the bytes are valid UTF-8, by the decoded text view as well (Phase 8-6-2B-R3C
/// Work A). This is safe Rust: no unsafe conversion and no new dependency.
#[derive(Clone, PartialEq, Eq)]
pub enum OriginalBytes {
    Utf8(std::sync::Arc<String>),
    /// R6 B01: `Arc<Vec<u8>>` moves the caller's `Vec` allocation without a second
    /// full copy (unlike `Arc<[u8]>` construction from a `Vec`, which copies). The
    /// byte content, immutability and strict-compare contracts are unchanged.
    Binary(std::sync::Arc<Vec<u8>>),
}

impl OriginalBytes {
    /// Moves `Vec<u8>` into the shared representation. Valid UTF-8 reuses the very same heap
    /// buffer for the text; invalid UTF-8 keeps the original bytes verbatim.
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        match String::from_utf8(bytes) {
            Ok(text) => Self::Utf8(std::sync::Arc::new(text)),
            Err(error) => Self::Binary(std::sync::Arc::new(error.into_bytes())),
        }
    }

    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Utf8(text) => text.as_bytes(),
            Self::Binary(bytes) => bytes,
        }
    }

    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// UTF-8 text view without re-validating. Only valid for the `Utf8` variant.
    pub fn as_valid_utf8(&self) -> Option<&str> {
        match self {
            Self::Utf8(text) => Some(text.as_str()),
            Self::Binary(_) => None,
        }
    }

    /// Whether two `OriginalBytes` views share the same heap allocation (Phase 8-6-2B-R3E Work D).
    pub fn ptr_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Utf8(left), Self::Utf8(right)) => std::sync::Arc::ptr_eq(left, right),
            (Self::Binary(left), Self::Binary(right)) => std::sync::Arc::ptr_eq(left, right),
            _ => false,
        }
    }
}

impl From<Vec<u8>> for OriginalBytes {
    fn from(value: Vec<u8>) -> Self {
        Self::from_vec(value)
    }
}

impl From<&[u8]> for OriginalBytes {
    fn from(value: &[u8]) -> Self {
        Self::Binary(std::sync::Arc::new(value.to_vec()))
    }
}

impl From<std::sync::Arc<[u8]>> for OriginalBytes {
    fn from(value: std::sync::Arc<[u8]>) -> Self {
        // The product open path passes `OriginalBytes` directly, so this fallback is only for
        // callers that already hold an `Arc<[u8]>` (bounded windows); it copies once into the
        // Vec-backed representation (R6 B01).
        Self::Binary(std::sync::Arc::new(value.to_vec()))
    }
}

#[derive(Clone)]
pub struct DecodedText(Arc<Source>);

struct Source {
    original: OriginalBytes,
    /// Text view. `Shared` borrows from `original` (BOM excluded); `Owned` is a decoded copy
    /// for non-UTF-8 sources; `Lazy` retains NO decoded text allocation (R6 cycle 2): the
    /// exact decoded length is recorded at decode time and the text is materialized on
    /// demand in `DecodedText::text()` (transient `Cow`), so a large non-UTF-8 document
    /// does not simultaneously retain original bytes + decoded String + Rope.
    text: TextData,
    encoding: Encoding,
    detection: Detection,
    bom_len: usize,
    boundaries: Option<Vec<Boundary>>,
    first_invalid: Option<usize>,
    needs_selection: bool,
    line_endings: LineEndings,
}

enum TextData {
    Shared(std::ops::Range<usize>),
    /// R6: `Arc<String>` lets a same-encoding reinterpretation share the already-decoded
    /// text allocation instead of decoding (and allocating) a second full copy.
    Owned(std::sync::Arc<String>),
    /// No retained decoded text; `text_len` is the exact decoded UTF-8 byte length
    /// computed during the single decode pass.
    Lazy {
        text_len: usize,
    },
}

#[derive(Clone, Copy)]
struct Boundary {
    text: usize,
    raw: usize,
    state: IsoState,
}

/// Exact heap allocation capacity breakdown of a decoded source (B-A3-R2-01).
/// Tracks managed Rust container capacities (`Arc<[u8]>`, `String`, `Vec<Boundary>`);
/// allocator-internal bucket rounding and process-wide RSS are distinct from this figure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodedCapacityBreakdown {
    pub raw_len: usize,
    pub text_len: usize,
    pub text_capacity: usize,
    /// Portion of `text_capacity` that is served by the shared original allocation (R3C).
    pub shared_text_bytes: usize,
    pub boundaries_len: usize,
    pub boundaries_capacity_bytes: usize,
}

impl DecodedCapacityBreakdown {
    pub fn total_allocated_bytes(&self) -> usize {
        self.raw_len
            .saturating_add(self.text_capacity.saturating_sub(self.shared_text_bytes))
            .saturating_add(self.boundaries_capacity_bytes)
    }
}

/// Checked upper bound on `Vec<Boundary>` bytes for an input of `raw_len` bytes (B-A3-R2-01).
/// A boundary checkpoint is recorded at most once every 1024 input bytes plus the initial entry.
pub fn max_boundary_table_bytes(raw_len: usize) -> Option<usize> {
    (raw_len / 1024)
        .checked_add(2)?
        .checked_mul(std::mem::size_of::<Boundary>())
}

/// Checked worst-case decoded UTF-8 byte length for an input of `raw_len` bytes (B-A3-R2-01).
/// Accounts for 3x expansion (Shift_JIS/CP932 halfwidth katakana or per-byte U+FFFD replacement
/// on invalid sequences across any encoding) and UTF-16 BMP/surrogate/odd-tail bounds.
pub fn worst_case_decoded_utf8_bytes(raw_len: usize, encoding: Option<Encoding>) -> Option<usize> {
    match encoding {
        Some(Encoding::Utf16Le | Encoding::Utf16Be) => raw_len.div_ceil(2).checked_mul(3),
        Some(
            Encoding::Ascii
            | Encoding::Utf8
            | Encoding::Utf8Bom
            | Encoding::ShiftJis
            | Encoding::Cp932
            | Encoding::EucJp
            | Encoding::Iso2022Jp,
        )
        | None => raw_len.checked_mul(3),
    }
}

/// Exact size in bytes of one decoder `Boundary` entry.
pub const fn boundary_entry_size_bytes() -> usize {
    std::mem::size_of::<Boundary>()
}

impl DecodedText {
    pub fn decode(bytes: impl Into<OriginalBytes>, selected: Option<Encoding>) -> Self {
        let original = bytes.into();
        let raw = original.as_slice();
        // An explicit encoding is used as it is; the Shift_JIS / CP932 rule (a second
        // pass over the whole document) only runs for automatic detection.
        let detection = if selected.is_some() {
            detect(raw)
        } else {
            detect_with_preference(raw, preferred_legacy_japanese())
        };
        let encoding = selected.unwrap_or(detection.suggested);
        let needs_selection = selected.is_none()
            && match detection.reason {
                DetectionReason::StrictDecoding
                | DetectionReason::Utf16BytePattern
                | DetectionReason::EscapeSequence => detection.candidates.len() > 1,
                _ => false,
            };
        let bom_len = bom_len(raw, encoding);
        let body = &raw[bom_len..];
        if matches!(encoding, Encoding::Utf8 | Encoding::Utf8Bom) {
            let valid = std::str::from_utf8(body);
            let _utf8_first_invalid = valid
                .as_ref()
                .err()
                .map(|error| bom_len + error.valid_up_to());
            let shared_text_range = bom_len..raw.len();
            let can_share = original.as_valid_utf8().is_some();
            let (text, first_invalid) = match valid {
                Ok(_) if can_share => {
                    // Safe zero-copy: the already-validated UTF-8 original directly backs the
                    // text view (BOM excluded). No second full-text allocation.
                    (TextData::Shared(shared_text_range), None)
                }
                Ok(_) => (
                    TextData::Lazy {
                        text_len: body.len(),
                    },
                    None,
                ),
                Err(_) => {
                    // R6 cycle 2: record the exact lossy length only; the text is
                    // materialized on demand (see materialize_text). Line-ending counts
                    // are computed from the raw body bytes below (CR/LF bytes never occur
                    // inside multi-byte UTF-8 sequences).
                    let exact_len: usize = body
                        .utf8_chunks()
                        .map(|chunk| {
                            chunk.valid().len() + if chunk.invalid().is_empty() { 0 } else { 3 }
                        })
                        .sum();
                    (
                        TextData::Lazy {
                            text_len: exact_len,
                        },
                        std::str::from_utf8(body)
                            .err()
                            .map(|e| bom_len + e.valid_up_to()),
                    )
                }
            };
            let line_endings = count_line_endings_bytes(body);
            return Self(Arc::new(Source {
                original,
                text,
                encoding,
                detection,
                bom_len,
                boundaries: None,
                first_invalid,
                needs_selection,
                line_endings,
            }));
        }
        if encoding == Encoding::Ascii && body.is_ascii() {
            let can_share = original.as_valid_utf8().is_some();
            let text_range = bom_len..raw.len();
            let owned = if can_share {
                None
            } else {
                Some(std::sync::Arc::new(
                    String::from_utf8(body.to_vec()).expect("ASCII is UTF-8"),
                ))
            };
            let line_endings = count_line_endings_bytes(body);
            return Self(Arc::new(Source {
                original,
                // ASCII is valid UTF-8: share the original buffer when it is already a String.
                text: if let Some(owned) = owned {
                    TextData::Owned(owned)
                } else {
                    TextData::Shared(text_range)
                },
                encoding,
                detection,
                bom_len,
                boundaries: None,
                first_invalid: None,
                needs_selection,
                line_endings,
            }));
        }

        // R6 cycle 2 single pass (zero output text allocation; per-character `decode_rs`
        // calls on non-ASCII legacy bytes may allocate a short <= 16 B transient `String`
        // inside encoding_rs that is dropped immediately — N-A3-R3-01): compute the exact
        // decoded length, boundary checkpoints, first-invalid offset and line-ending counts
        // without retaining the decoded String. `text()` materializes on demand.
        let mut exact_text_bytes = 0usize;
        let mut boundaries = Vec::with_capacity((raw.len() / 1024).saturating_add(2));
        boundaries.push(Boundary {
            text: 0,
            raw: bom_len,
            state: IsoState::Ascii,
        });
        let mut line_endings = LineEndings::default();
        let mut pending_cr = false;
        let mut first_invalid = None;
        {
            let mut offset = bom_len;
            let mut last_checkpoint = bom_len;
            let mut state = IsoState::Ascii;
            while offset < raw.len() {
                match decode_unit(&raw[offset..], encoding, state) {
                    Some(unit) => {
                        offset += unit.width;
                        state = unit.state;
                        if let Some(character) = unit.character {
                            match character {
                                '\r' => {
                                    if pending_cr {
                                        line_endings.cr += 1;
                                    }
                                    pending_cr = true;
                                }
                                '\n' => {
                                    if pending_cr {
                                        line_endings.crlf += 1;
                                    } else {
                                        line_endings.lf += 1;
                                    }
                                    pending_cr = false;
                                }
                                _ => {
                                    if pending_cr {
                                        line_endings.cr += 1;
                                        pending_cr = false;
                                    }
                                }
                            }
                            exact_text_bytes += character.len_utf8();
                            if offset - last_checkpoint >= 1024 {
                                boundaries.push(Boundary {
                                    text: exact_text_bytes,
                                    raw: offset,
                                    state,
                                });
                                last_checkpoint = offset;
                            }
                        }
                    }
                    None => {
                        first_invalid.get_or_insert(offset);
                        if pending_cr {
                            line_endings.cr += 1;
                            pending_cr = false;
                        }
                        offset += if matches!(encoding, Encoding::Utf16Le | Encoding::Utf16Be) {
                            raw.len().saturating_sub(offset).min(2)
                        } else {
                            1
                        };
                        exact_text_bytes += '\u{fffd}'.len_utf8();
                    }
                }
            }
            if pending_cr {
                line_endings.cr += 1;
            }
        }
        // Exact-capacity contract for the (small) boundary table: shrink the estimate
        // reservation to the actual checkpoint count.
        boundaries.shrink_to_fit();

        Self(Arc::new(Source {
            original,
            text: TextData::Lazy {
                text_len: exact_text_bytes,
            },
            encoding,
            detection,
            bom_len,
            boundaries: Some(boundaries),
            first_invalid,
            needs_selection,
            line_endings,
        }))
    }

    /// Returns exact container capacities held by this `DecodedText` (B-A3-R2-01).
    pub fn capacity_breakdown(&self) -> DecodedCapacityBreakdown {
        let (boundaries_len, boundaries_capacity_bytes) = match &self.0.boundaries {
            Some(b) => (
                b.len(),
                b.capacity().saturating_mul(std::mem::size_of::<Boundary>()),
            ),
            None => (0, 0),
        };
        let (text_len, text_capacity, shared_text_bytes) = match &self.0.text {
            // The shared allocation backs the whole original; the text view excludes BOM.
            TextData::Shared(range) => {
                let len = range.end.saturating_sub(range.start);
                (len, len, len)
            }
            TextData::Owned(text) => (text.len(), text.capacity(), 0),
            // R6: no retained decoded allocation; transient materialization on demand is
            // not counted as retained capacity.
            TextData::Lazy { text_len } => (*text_len, 0, 0),
        };
        DecodedCapacityBreakdown {
            raw_len: self.0.original.len(),
            text_len,
            text_capacity,
            shared_text_bytes,
            boundaries_len,
            boundaries_capacity_bytes,
        }
    }

    pub fn allocated_bytes(&self) -> usize {
        self.capacity_breakdown().total_allocated_bytes()
    }

    /// Decoded text view. `Shared`/`Owned` sources borrow without copying; `Lazy` sources
    /// (R6 cycle 2, most non-UTF-8 documents) materialize a transient owned `String` that
    /// the caller typically consumes immediately (rope construction, save streaming),
    /// avoiding a permanently retained second full-text allocation. Materialization is
    /// deterministic: same parameters always produce the same string.
    pub fn text(&self) -> std::borrow::Cow<'_, str> {
        source_text_cow(&self.0)
    }

    /// Exact decoded text byte length without materializing the text (R6 cycle 2).
    pub fn text_len(&self) -> usize {
        match &self.0.text {
            TextData::Shared(range) => range.end.saturating_sub(range.start),
            TextData::Owned(text) => text.len(),
            TextData::Lazy { text_len } => *text_len,
        }
    }

    /// Character starting at decoded byte offset `text_pos`, or `None` if `text_pos` is
    /// mid-character / at end. For `Lazy` sources this decodes only from the nearest
    /// boundary checkpoint (bounded work), without materializing the whole text.
    pub fn char_at(&self, text_pos: usize) -> Option<char> {
        match &self.0.text {
            TextData::Shared(range) => {
                let slice = &self
                    .0
                    .original
                    .as_valid_utf8()
                    .expect("shared text is UTF-8")[range.clone()];
                slice
                    .is_char_boundary(text_pos)
                    .then(|| slice[text_pos..].chars().next())?
            }
            TextData::Owned(text) => text
                .is_char_boundary(text_pos)
                .then(|| text[text_pos..].chars().next())?,
            TextData::Lazy { .. } => self.lazy_char_scan(text_pos, true),
        }
    }

    /// Character ending at decoded byte offset `text_pos` (i.e. the char whose end is
    /// `text_pos`), or `None` if there is none / `text_pos` is mid-character.
    pub fn char_before(&self, text_pos: usize) -> Option<char> {
        match &self.0.text {
            TextData::Shared(range) => {
                let slice = &self
                    .0
                    .original
                    .as_valid_utf8()
                    .expect("shared text is UTF-8")[range.clone()];
                slice
                    .is_char_boundary(text_pos)
                    .then(|| slice[..text_pos].chars().next_back())?
            }
            TextData::Owned(text) => text
                .is_char_boundary(text_pos)
                .then(|| text[..text_pos].chars().next_back())?,
            TextData::Lazy { .. } => self.lazy_char_scan(text_pos, false),
        }
    }

    fn lazy_char_scan(&self, text_pos: usize, at: bool) -> Option<char> {
        let source = &self.0;
        let raw = source.original.as_slice();
        // R6-R1 (R6-01): for char_before, start from a checkpoint STRICTLY before
        // text_pos so the preceding character is actually decoded (prev tracking);
        // starting AT text_pos would lose it. char_at may start exactly at text_pos.
        let checkpoint = source
            .boundaries
            .as_ref()
            .and_then(|bs| {
                let idx = if at {
                    bs.partition_point(|b| b.text <= text_pos)
                } else {
                    bs.partition_point(|b| b.text < text_pos)
                };
                idx.checked_sub(1).map(|i| bs[i])
            })
            .unwrap_or(Boundary {
                text: 0,
                raw: source.bom_len,
                state: IsoState::Ascii,
            });
        let mut offset = checkpoint.raw;
        let mut state = checkpoint.state;
        let mut text_off = checkpoint.text;
        let mut prev: Option<char> = None;
        while offset < raw.len() {
            match decode_unit(&raw[offset..], source.encoding, state) {
                Some(unit) => {
                    let character = unit.character;
                    offset += unit.width;
                    state = unit.state;
                    if let Some(c) = character {
                        if text_off == text_pos {
                            return if at { Some(c) } else { prev };
                        }
                        if text_off > text_pos {
                            return None;
                        }
                        prev = Some(c);
                        text_off += c.len_utf8();
                    }
                }
                None => {
                    if text_off == text_pos {
                        return if at { Some('\u{fffd}') } else { prev };
                    }
                    if text_off > text_pos {
                        return None;
                    }
                    prev = Some('\u{fffd}');
                    offset += if matches!(source.encoding, Encoding::Utf16Le | Encoding::Utf16Be) {
                        raw.len().saturating_sub(offset).min(2)
                    } else {
                        1
                    };
                    text_off += '\u{fffd}'.len_utf8();
                }
            }
        }
        if at {
            None
        } else if text_off == text_pos {
            prev
        } else {
            None
        }
    }

    /// Decoded text for a byte range, materializing only that segment for `Lazy` sources
    /// (segment decode starts at the nearest boundary checkpoint, so work is bounded by
    /// the checkpoint spacing plus the segment length). Used by tracker edit validation
    /// instead of materializing the whole document per edit.
    pub fn text_range(&self, range: std::ops::Range<usize>) -> std::borrow::Cow<'_, str> {
        match &self.0.text {
            TextData::Shared(shared) => std::borrow::Cow::Borrowed(
                &self
                    .0
                    .original
                    .as_valid_utf8()
                    .expect("shared text is UTF-8")
                    [(shared.start + range.start)..(shared.start + range.end)],
            ),
            TextData::Owned(text) => std::borrow::Cow::Borrowed(&text[range]),
            TextData::Lazy { .. } => {
                let source = &self.0;
                let raw = source.original.as_slice();
                let checkpoint = source
                    .boundaries
                    .as_ref()
                    .and_then(|bs| {
                        let idx = bs.partition_point(|b| b.text <= range.start);
                        idx.checked_sub(1).map(|i| bs[i])
                    })
                    .unwrap_or(Boundary {
                        text: 0,
                        raw: source.bom_len,
                        state: IsoState::Ascii,
                    });
                let mut out = String::with_capacity(range.end.saturating_sub(range.start));
                let mut offset = checkpoint.raw;
                let mut state = checkpoint.state;
                let mut text_off = checkpoint.text;
                while offset < raw.len() && text_off < range.end {
                    match decode_unit(&raw[offset..], source.encoding, state) {
                        Some(unit) => {
                            offset += unit.width;
                            state = unit.state;
                            if let Some(character) = unit.character {
                                if text_off >= range.start {
                                    out.push(character);
                                }
                                text_off += character.len_utf8();
                            }
                        }
                        None => {
                            if text_off >= range.start {
                                out.push('\u{fffd}');
                            }
                            offset +=
                                if matches!(source.encoding, Encoding::Utf16Le | Encoding::Utf16Be)
                                {
                                    raw.len().saturating_sub(offset).min(2)
                                } else {
                                    1
                                };
                            text_off += '\u{fffd}'.len_utf8();
                        }
                    }
                }
                std::borrow::Cow::Owned(out)
            }
        }
    }

    /// Returns an equivalent decoded text with the explicit-selection requirement cleared,
    /// sharing the same original bytes and decoded text allocations (R6 B03). Used when the
    /// user reinterprets with the encoding that was already decoded: the logical text is
    /// identical by construction (same allocation), so no second decode (and no second
    /// full-text String) is needed. Invalid-content state (`first_invalid`) is preserved,
    /// so a document with undecodable bytes stays read-only.
    pub fn with_selection_confirmed(&self) -> Self {
        Self(Arc::new(Source {
            original: self.0.original.clone(),
            text: match &self.0.text {
                TextData::Shared(range) => TextData::Shared(range.clone()),
                TextData::Owned(text) => TextData::Owned(Arc::clone(text)),
                TextData::Lazy { text_len } => TextData::Lazy {
                    text_len: *text_len,
                },
            },
            encoding: self.0.encoding,
            detection: self.0.detection.clone(),
            bom_len: self.0.bom_len,
            boundaries: self.0.boundaries.clone(),
            first_invalid: self.0.first_invalid,
            needs_selection: false,
            line_endings: self.0.line_endings,
        }))
    }

    pub fn encoding(&self) -> Encoding {
        self.0.encoding
    }

    pub fn original_bytes(&self) -> &[u8] {
        self.0.original.as_slice()
    }

    pub fn detection(&self) -> &Detection {
        &self.0.detection
    }

    pub fn first_invalid_byte(&self) -> Option<usize> {
        self.0.first_invalid
    }

    pub fn is_read_only(&self) -> bool {
        self.first_invalid_byte().is_some() || self.0.needs_selection
    }

    pub fn line_endings(&self) -> LineEndings {
        self.0.line_endings
    }

    pub fn has_bom(&self) -> bool {
        self.0.bom_len != 0
    }

    pub fn track(&self) -> TrackedText {
        // R6 cycle 2: use the recorded length — never materialize the text here.
        let text_len = self.text_len();
        let pieces = if text_len == 0 {
            Vec::new()
        } else {
            vec![Piece::Source(0..text_len)]
        };
        TrackedText {
            source: self.clone(),
            pieces: Arc::new(pieces),
            edit_bytes: 0,
        }
    }

    pub fn apply(&self, edits: &[TextEdit<'_>]) -> Result<Vec<u8>, CodecError> {
        let mut tracker = self.track();
        tracker.edit(edits)?;
        tracker.bytes_for_save()
    }
}

fn bom_len(bytes: &[u8], encoding: Encoding) -> usize {
    let expected = match encoding {
        Encoding::Utf8Bom => UTF8_BOM,
        Encoding::Utf16Le => UTF16_LE_BOM,
        Encoding::Utf16Be => UTF16_BE_BOM,
        _ => return 0,
    };
    if bytes.starts_with(expected) {
        expected.len()
    } else {
        0
    }
}

/// Added text is joined to the added piece before it up to this size.
const ADDED_PIECE_JOIN_BYTES: usize = 1024;

#[derive(Clone)]
enum Piece {
    Source(Range<usize>),
    Added(Arc<str>, Range<usize>),
}

impl Piece {
    fn subset(&self, local: Range<usize>) -> Self {
        match self {
            Self::Source(range) => {
                Self::Source((range.start + local.start)..(range.start + local.end))
            }
            Self::Added(text, range) => Self::Added(
                text.clone(),
                (range.start + local.start)..(range.start + local.end),
            ),
        }
    }
}

/// Cloneable provenance snapshot. The app restores its matching instance on undo and redo.
#[derive(Clone)]
pub struct TrackedText {
    source: DecodedText,
    pieces: Arc<Vec<Piece>>,
    /// What the last edit allocated: the piece list and the added text.
    edit_bytes: usize,
}

impl TrackedText {
    /// Phase 8-8-1: the encoding and BOM of the original bytes this text
    /// copies for its unedited parts.
    pub fn source_encoding(&self) -> (Encoding, bool) {
        (self.source.encoding(), self.source.has_bom())
    }

    /// Phase 8-10-1-R1: the bytes the edit that made this state allocated for it (its piece list
    /// and the text it added). Every undo step keeps its own.
    pub fn edit_bytes(&self) -> usize {
        self.edit_bytes
    }

    /// Phase 8-10-1-R1: the piece list and every text added to the source this state refers to,
    /// also what earlier states that are gone had allocated.
    pub fn kept_bytes(&self) -> usize {
        let added: std::collections::BTreeMap<_, _> = self
            .pieces
            .iter()
            .filter_map(|piece| match piece {
                Piece::Added(text, _) => Some((text.as_ptr(), text.len())),
                Piece::Source(_) => None,
            })
            .collect();
        added.values().sum::<usize>() + self.pieces.capacity() * size_of::<Piece>()
    }

    /// Phase 8-10-1-R1: the size of the original bytes this text keeps in memory.
    pub fn source_len(&self) -> usize {
        self.source.original_bytes().len()
    }

    /// Phase 8-10-1-R1: whether those bytes are the very ones `decoded` holds.
    pub fn has_source_of(&self, decoded: &DecodedText) -> bool {
        std::ptr::eq(self.source.original_bytes(), decoded.original_bytes())
    }

    pub fn byte_len(&self) -> usize {
        // R6 cycle 2: piece lengths are range lengths — no decoded text materialization.
        self.pieces
            .iter()
            .map(|piece| match piece {
                Piece::Source(range) => range.len(),
                Piece::Added(_, range) => range.len(),
            })
            .sum()
    }

    pub fn edit(&mut self, edits: &[TextEdit<'_>]) -> Result<(), CodecError> {
        if edits.is_empty() {
            return Ok(());
        }
        if let Some(byte) = self.source.first_invalid_byte() {
            return Err(CodecError::InvalidSource {
                encoding: self.source.encoding(),
                byte,
            });
        }
        if self.source.is_read_only() {
            return Err(CodecError::EncodingNeedsSelection);
        }
        let mut ordered: Vec<_> = edits.iter().collect();
        ordered.sort_by_key(|edit| (edit.range.start, edit.range.end));
        for edit in &ordered {
            let range = edit.range.start.0..edit.range.end.0;
            if range.start > range.end
                || !self.is_boundary(range.start)
                || !self.is_boundary(range.end)
            {
                return Err(CodecError::InvalidRange(range.clone()));
            }
        }
        if ordered.windows(2).any(|pair| {
            pair[0].range.end > pair[1].range.start || pair[0].range.start == pair[1].range.start
        }) {
            return Err(CodecError::OverlappingEdits);
        }
        let mut pieces = Vec::new();
        let mut added = 0usize;
        let mut position = 0;
        let mut piece_index = 0;
        let mut piece_start = 0;
        let mut copy_through = |limit, copy, output: &mut Vec<Piece>| {
            while position < limit {
                let piece = &self.pieces[piece_index];
                let piece_len = match piece {
                    Piece::Source(range) => range.len(),
                    Piece::Added(_, range) => range.len(),
                };
                let piece_end = piece_start + piece_len;
                let until = piece_end.min(limit);
                if copy {
                    output.push(piece.subset((position - piece_start)..(until - piece_start)));
                }
                position = until;
                if until == piece_end {
                    piece_index += 1;
                    piece_start = piece_end;
                }
            }
        };
        for edit in ordered {
            copy_through(edit.range.start.0, true, &mut pieces);
            copy_through(edit.range.end.0, false, &mut pieces);
            if !edit.replacement.is_empty() {
                added += self.add(&mut pieces, edit.replacement);
            }
        }
        copy_through(self.byte_len(), true, &mut pieces);
        self.edit_bytes = added + pieces.capacity() * size_of::<Piece>();
        self.pieces = Arc::new(pieces);
        Ok(())
    }

    /// Appends added text to `pieces`; text typed right behind a short added piece joins it.
    /// Every undo step keeps its own piece list, so one piece per typed character made the
    /// memory grow with (undo steps) x (characters typed) (Phase 8-10-1).
    /// Returns the bytes of text this allocated.
    fn add(&self, pieces: &mut Vec<Piece>, replacement: &str) -> usize {
        // ISO-2022-JP: each piece is encoded with its own escape sequences; its bytes stay as
        // they were.
        if self.source.encoding() != Encoding::Iso2022Jp
            && let Some(Piece::Added(text, range)) = pieces.last_mut()
            && range.len() + replacement.len() <= ADDED_PIECE_JOIN_BYTES
        {
            let joined = [&text[range.clone()], replacement].concat();
            *range = 0..joined.len();
            *text = Arc::from(joined);
            return range.len();
        }
        pieces.push(Piece::Added(Arc::from(replacement), 0..replacement.len()));
        replacement.len()
    }

    fn is_boundary(&self, position: usize) -> bool {
        // R6 cycle 2: char-level checks decode only around the candidate boundary
        // (nearest checkpoint), never the whole document text.
        let mut piece_start = 0usize;
        let mut prev_last: Option<char> = None;
        for piece in self.pieces.iter() {
            let piece_len = match piece {
                Piece::Source(range) => range.len(),
                Piece::Added(_, range) => range.len(),
            };
            if position == piece_start {
                let first = match piece {
                    Piece::Source(range) => self.source.char_at(range.start),
                    Piece::Added(added, range) => added[range.clone()].chars().next(),
                };
                return !(prev_last == Some('\r') && first == Some('\n'));
            }
            if position < piece_start + piece_len {
                return match piece {
                    Piece::Source(range) => {
                        // Tracker coordinates differ from source-text coordinates by the
                        // preceding pieces; convert before querying the source text.
                        let source_pos = range.start + (position - piece_start);
                        match self.source.char_at(source_pos) {
                            Some(cur) => {
                                !(self.source.char_before(source_pos) == Some('\r') && cur == '\n')
                            }
                            None => false,
                        }
                    }
                    Piece::Added(added, range) => {
                        let slice = &added[range.clone()];
                        let rel = position - piece_start;
                        if !slice.is_char_boundary(rel) {
                            false
                        } else {
                            let prev = slice[..rel].chars().next_back();
                            let cur = slice[rel..].chars().next();
                            !(prev == Some('\r') && cur == Some('\n'))
                        }
                    }
                };
            }
            prev_last = match piece {
                Piece::Source(range) => self.source.char_before(range.end),
                Piece::Added(added, range) => added[range.clone()].chars().next_back(),
            };
            piece_start += piece_len;
        }
        position == piece_start
    }

    pub fn bytes_for_save(&self) -> Result<Vec<u8>, CodecError> {
        let source = &self.source.0;
        if self.source.is_read_only() {
            return Ok(source.original.as_slice().to_vec());
        }
        let mut output = source.original.as_slice()[..source.bom_len].to_vec();
        let mut state = IsoState::Ascii;
        let mut cursor = 0;
        for piece in self.pieces.iter() {
            match piece {
                Piece::Source(range) => {
                    let begin = source.boundary(range.start);
                    let end = source.boundary(range.end);
                    let raw = &source.original.as_slice()[begin.raw..end.raw];
                    if source.encoding == Encoding::Iso2022Jp {
                        attach_original(raw, begin.state, &mut state, &mut output);
                        state = end.state;
                    }
                    output.extend_from_slice(raw);
                }
                Piece::Added(text, range) => {
                    let mut bytes = encode_body(&text[range.clone()], source.encoding)
                        .map_err(|error| offset_error(error, cursor))?;
                    if source.encoding == Encoding::Iso2022Jp {
                        attach_original(&bytes, IsoState::Ascii, &mut state, &mut output);
                        state = IsoState::Ascii;
                    }
                    output.append(&mut bytes);
                }
            }
            cursor += match piece {
                Piece::Source(range) => range.len(),
                Piece::Added(_, range) => range.len(),
            };
        }
        if source.encoding == Encoding::Iso2022Jp {
            let after = source.boundary(self.source.text_len());
            let tail = &source.original.as_slice()[after.raw..];
            attach_original(tail, after.state, &mut state, &mut output);
            output.extend_from_slice(tail);
            if !valid(&output, source.encoding) {
                return Err(CodecError::IncompatibleState { byte: cursor });
            }
        }
        Ok(output)
    }

    /// Exact on-disk byte length including BOM, computed by the same chunked state machine as
    /// [`Self::stream_for_save`] without allocating output (Phase 8-6-2B-R3D B-02).
    /// Encoding failures are reported, never swallowed.
    pub fn save_len_bytes(&self) -> Result<usize, SaveStreamError> {
        let mut len = 0usize;
        self.stream_for_save(&mut |chunk| {
            len = len.saturating_add(chunk.len());
            Ok(())
        })?;
        Ok(len)
    }

    /// Emits the exact save byte stream in bounded chunks (<= 64 KiB per callback).
    ///
    /// This is the single encoder used by length counting, SHA-256, the temporary-file write and
    /// the strict re-verification, so all four observe identical bytes. Unchanged source ranges
    /// are reused verbatim; edited ranges are encoded incrementally while ISO-2022-JP escape
    /// state is carried across chunk and piece boundaries (Phase 8-6-2B-R3D Work B/C).
    pub fn stream_for_save(
        &self,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<(), SaveStreamError> {
        let source = &self.source.0;
        let original = source.original.as_slice();
        let mut emitter = SaveEmitter::new(sink);
        if self.source.is_read_only() {
            emitter.emit(original)?;
            emitter.finish()?;
            return Ok(());
        }
        emitter.emit(&original[..source.bom_len])?;
        // R6 cycle 2: no full-text materialization — Source pieces emit raw original
        // slices and Added pieces carry their own text; cursor advances by range length.
        let mut state = IsoState::Ascii;
        let mut cursor = 0usize;
        for piece in self.pieces.iter() {
            match piece {
                Piece::Source(range) => {
                    let begin = source.boundary(range.start);
                    let end = source.boundary(range.end);
                    let raw = &original[begin.raw..end.raw];
                    if source.encoding == Encoding::Iso2022Jp {
                        // Mirrors `attach_original`: emit the required escape only when the
                        // current state differs and the raw slice does not self-introduce one.
                        if !raw.is_empty()
                            && state != begin.state
                            && raw.get(..3).and_then(escape_state).is_none()
                        {
                            emitter.emit(begin.state.escape())?;
                        }
                        state = end.state;
                    }
                    emitter.emit(raw)?;
                }
                Piece::Added(added, range) => {
                    let sub = &added[range.clone()];
                    if matches!(source.encoding, Encoding::Utf8 | Encoding::Utf8Bom) {
                        // UTF-8 save bytes are exactly the UTF-8 text bytes (`encode_body`
                        // uses `text.as_bytes()`), so emit them directly in bounded chunks.
                        emitter.emit(sub.as_bytes())?;
                        cursor = cursor.saturating_add(sub.len());
                        continue;
                    }
                    if matches!(source.encoding, Encoding::Utf16Le | Encoding::Utf16Be) {
                        // Encode in bounded runs of whole scalars (never splitting a surrogate).
                        let mut staged = [0u8; 512];
                        let mut used = 0usize;
                        for character in sub.chars() {
                            let mut units = [0u16; 2];
                            let encoded = character.encode_utf16(&mut units);
                            for unit in encoded {
                                let bytes = if source.encoding == Encoding::Utf16Le {
                                    unit.to_le_bytes()
                                } else {
                                    unit.to_be_bytes()
                                };
                                if used + 2 > staged.len() {
                                    emitter.emit(&staged[..used])?;
                                    used = 0;
                                }
                                staged[used..used + 2].copy_from_slice(&bytes);
                                used += 2;
                            }
                        }
                        if used > 0 {
                            emitter.emit(&staged[..used])?;
                        }
                        cursor = cursor.saturating_add(sub.len());
                        continue;
                    }
                    if source.encoding == Encoding::Iso2022Jp
                        && state != IsoState::Ascii
                        && sub
                            .chars()
                            .next()
                            .and_then(iso_character_stack)
                            .is_some_and(|(first_state, _)| first_state == IsoState::Ascii)
                    {
                        // Mirror `attach_original(&bytes, IsoState::Ascii, ...)`: it emits the
                        // return-to-ASCII escape only when the inserted run does not itself
                        // begin with an escape sequence (i.e. its first scalar is plain ASCII).
                        emitter.emit(IsoState::Ascii.escape())?;
                    }
                    let mut inner = IsoState::Ascii;
                    for (offset, character) in sub.char_indices() {
                        if source.encoding == Encoding::Iso2022Jp {
                            let Some((next, raw)) = iso_character_stack(character) else {
                                return Err(SaveStreamError::Codec(CodecError::Unrepresentable {
                                    encoding: source.encoding,
                                    byte: cursor.saturating_add(offset),
                                    character,
                                }));
                            };
                            if inner != next {
                                emitter.emit(next.escape())?;
                                inner = next;
                            }
                            emitter.emit(raw.as_slice())?;
                        } else {
                            let Some(raw) = stateless_character_stack(source.encoding, character)
                            else {
                                return Err(SaveStreamError::Codec(CodecError::Unrepresentable {
                                    encoding: source.encoding,
                                    byte: cursor.saturating_add(offset),
                                    character,
                                }));
                            };
                            emitter.emit(raw.as_slice())?;
                        }
                    }
                    // `encode_body` returns to ASCII at the end of every added run.
                    if source.encoding == Encoding::Iso2022Jp && inner != IsoState::Ascii {
                        emitter.emit(IsoState::Ascii.escape())?;
                    }
                    state = IsoState::Ascii;
                }
            }
            cursor = cursor.saturating_add(match piece {
                Piece::Source(range) => range.len(),
                Piece::Added(_, range) => range.len(),
            });
        }
        if source.encoding == Encoding::Iso2022Jp {
            let after = source.boundary(self.source.text_len());
            let tail = &original[after.raw..];
            if !tail.is_empty()
                && state != after.state
                && tail.get(..3).and_then(escape_state).is_none()
            {
                emitter.emit(after.state.escape())?;
            }
            emitter.emit(tail)?;
        }
        emitter.finish()?;
        Ok(())
    }
}

/// Bounded save-byte emitter: coalesces small writes and splits large slices so the sink never
/// receives more than [`SaveEmitter::CAP`] bytes and no document-sized temporary is allocated.
struct SaveEmitter<'a> {
    sink: &'a mut dyn FnMut(&[u8]) -> io::Result<()>,
    buffer: Vec<u8>,
}

impl<'a> SaveEmitter<'a> {
    const CAP: usize = 64 * 1024;

    fn new(sink: &'a mut dyn FnMut(&[u8]) -> io::Result<()>) -> Self {
        Self {
            sink,
            buffer: Vec::with_capacity(Self::CAP),
        }
    }

    fn emit(&mut self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let space = Self::CAP - self.buffer.len();
            let take = space.min(data.len());
            self.buffer.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buffer.len() == Self::CAP {
                (self.sink)(&self.buffer)?;
                self.buffer.clear();
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        if !self.buffer.is_empty() {
            (self.sink)(&self.buffer)?;
            self.buffer.clear();
        }
        Ok(())
    }
}

/// Bounded source of exact save bytes from an immutable document generation (R3C Work B).
/// Implementations never materialize the whole encoded output.
pub trait SaveByteSource {
    /// Exact on-disk byte length. Falls back to a bounded upper bound only when the encoding
    /// cannot represent the edited content, in which case `write_to` reports the exact error.
    fn len(&self) -> Result<usize, SaveStreamError>;

    fn is_empty(&self) -> Result<bool, SaveStreamError> {
        self.len().map(|len| len == 0)
    }

    fn write_to(&self, out: &mut dyn io::Write) -> std::io::Result<()>;
}

/// Bounded save-byte source for a document generation that has no original-byte provenance
/// (new, Save As, recovered, or otherwise untracked documents). The immutable snapshot chunks are
/// encoded directly with a single state-holding encoder: no full UTF-8 `String` and no full
/// encoded `Vec` is ever materialized (Phase 8-6-2B-R3E Work B).
pub struct SnapshotSaveSource {
    snapshot: momiji_core::Snapshot,
    encoding: Encoding,
    bom: bool,
}

impl SnapshotSaveSource {
    pub fn new(snapshot: momiji_core::Snapshot, encoding: Encoding, bom: bool) -> Self {
        Self {
            snapshot,
            encoding,
            bom,
        }
    }

    fn prefix(&self) -> &'static [u8] {
        match (self.encoding, self.bom) {
            (Encoding::Utf8Bom, _) | (Encoding::Utf8, true) => UTF8_BOM,
            (Encoding::Utf16Le, true) => UTF16_LE_BOM,
            (Encoding::Utf16Be, true) => UTF16_BE_BOM,
            _ => &[],
        }
    }

    /// Mirrors [`encode_with_prefix`] byte-for-byte while emitting at most
    /// [`SaveEmitter::CAP`] bytes per callback.
    fn encode_stream(
        &self,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<(), SaveStreamError> {
        let mut emitter = SaveEmitter::new(sink);
        emitter.emit(self.prefix())?;
        let encoding = self.encoding;
        match encoding {
            Encoding::Utf8 | Encoding::Utf8Bom => {
                for chunk in self.snapshot.chunks() {
                    emitter.emit(chunk.as_bytes())?;
                }
            }
            Encoding::Utf16Le | Encoding::Utf16Be => {
                for chunk in self.snapshot.chunks() {
                    for character in chunk.chars() {
                        let mut units = [0u16; 2];
                        for unit in character.encode_utf16(&mut units) {
                            let bytes = if encoding == Encoding::Utf16Le {
                                unit.to_le_bytes()
                            } else {
                                unit.to_be_bytes()
                            };
                            emitter.emit(&bytes)?;
                        }
                    }
                }
            }
            _ => {
                let mut state = IsoState::Ascii;
                let mut cursor = 0usize;
                for chunk in self.snapshot.chunks() {
                    for (offset, character) in chunk.char_indices() {
                        if encoding == Encoding::Iso2022Jp {
                            let Some((next, raw)) = iso_character_stack(character) else {
                                return Err(SaveStreamError::Codec(CodecError::Unrepresentable {
                                    encoding,
                                    byte: cursor.saturating_add(offset),
                                    character,
                                }));
                            };
                            if state != next {
                                emitter.emit(next.escape())?;
                                state = next;
                            }
                            emitter.emit(raw.as_slice())?;
                        } else {
                            let Some(raw) = stateless_character_stack(encoding, character) else {
                                return Err(SaveStreamError::Codec(CodecError::Unrepresentable {
                                    encoding,
                                    byte: cursor.saturating_add(offset),
                                    character,
                                }));
                            };
                            emitter.emit(raw.as_slice())?;
                        }
                    }
                    cursor = cursor.saturating_add(chunk.len());
                }
                if encoding == Encoding::Iso2022Jp && state != IsoState::Ascii {
                    emitter.emit(IsoState::Ascii.escape())?;
                }
            }
        }
        emitter.finish()?;
        Ok(())
    }
}

impl SaveByteSource for SnapshotSaveSource {
    fn len(&self) -> Result<usize, SaveStreamError> {
        let mut len = 0usize;
        self.encode_stream(&mut |chunk| {
            len = len.saturating_add(chunk.len());
            Ok(())
        })?;
        Ok(len)
    }

    fn write_to(&self, out: &mut dyn io::Write) -> io::Result<()> {
        self.encode_stream(&mut |chunk| out.write_all(chunk))
            .map_err(|error| match error {
                SaveStreamError::Io(error) => error,
                SaveStreamError::Codec(error) => io::Error::other(format!("{error}")),
            })
    }
}

/// Phase 8-8-1: checks, without writing anything, that every character of
/// `chunks` (UTF-8 text in order) can be saved in `encoding` and reads back as
/// the same character. Returns the first offending character with its UTF-8
/// byte offset in the text. Bounded memory: one character at a time.
///
/// `bom` is whether the save writes a byte order mark. Without one, a text
/// that starts with U+FEFF would be read back as a BOM and lose that
/// character, so it is refused for the Unicode encodings.
pub fn check_encodable<'a>(
    chunks: impl IntoIterator<Item = &'a str>,
    encoding: Encoding,
    bom: bool,
) -> Result<(), CodecError> {
    let mut chunks = chunks
        .into_iter()
        .filter(|chunk| !chunk.is_empty())
        .peekable();
    let writes_bom = bom || encoding == Encoding::Utf8Bom;
    if matches!(
        encoding,
        Encoding::Utf8 | Encoding::Utf8Bom | Encoding::Utf16Le | Encoding::Utf16Be
    ) {
        // Every Unicode scalar value has an exact UTF-8 / UTF-16 form; only a
        // leading U+FEFF without a written BOM would be misread as one, and in
        // BOM-less UTF-16 a leading U+FFFE is written as the opposite byte
        // order's BOM (FE FF / FF FE).
        let utf16 = matches!(encoding, Encoding::Utf16Le | Encoding::Utf16Be);
        let first = chunks.peek().and_then(|chunk| chunk.chars().next());
        if !writes_bom
            && let Some(character) = first
            && (character == '\u{feff}' || (utf16 && character == '\u{fffe}'))
        {
            return Err(CodecError::RoundTripMismatch {
                encoding,
                byte: 0,
                character,
                decoded: None,
            });
        }
        return Ok(());
    }
    let mut cursor = 0usize;
    for chunk in chunks {
        for (offset, character) in chunk.char_indices() {
            let byte = cursor.saturating_add(offset);
            let (state, raw) = if encoding == Encoding::Iso2022Jp {
                iso_character_stack(character).ok_or(CodecError::Unrepresentable {
                    encoding,
                    byte,
                    character,
                })?
            } else {
                (
                    IsoState::Ascii,
                    stateless_character_stack(encoding, character).ok_or(
                        CodecError::Unrepresentable {
                            encoding,
                            byte,
                            character,
                        },
                    )?,
                )
            };
            let decoded = decode_unit(raw.as_slice(), encoding, state)
                .filter(|unit| unit.width == raw.as_slice().len())
                .and_then(|unit| unit.character);
            if decoded != Some(character) {
                return Err(CodecError::RoundTripMismatch {
                    encoding,
                    byte,
                    character,
                    decoded,
                });
            }
        }
        cursor = cursor.saturating_add(chunk.len());
    }
    Ok(())
}

/// Wrapper exposing an immutable byte slice as a bounded `SaveByteSource` (used where an
/// already-materialized original is intentionally reused, e.g. external-change comparison).
pub struct FixedByteSource<'a>(pub &'a [u8]);

impl SaveByteSource for FixedByteSource<'_> {
    fn len(&self) -> Result<usize, SaveStreamError> {
        Ok(self.0.len())
    }

    fn write_to(&self, out: &mut dyn io::Write) -> io::Result<()> {
        out.write_all(self.0)
    }
}

impl SaveByteSource for TrackedText {
    fn len(&self) -> Result<usize, SaveStreamError> {
        self.save_len_bytes()
    }

    fn write_to(&self, out: &mut dyn io::Write) -> std::io::Result<()> {
        self.stream_for_save(&mut |chunk| out.write_all(chunk))
            .map_err(|error| match error {
                SaveStreamError::Io(error) => error,
                SaveStreamError::Codec(error) => std::io::Error::other(format!("{error}")),
            })
    }
}

/// Error type for bounded streaming save. `Codec` keeps the exact encoding error contract;
/// `Io` forwards sink failures (short writes, ENOSPC, EIO) unchanged.
#[derive(Debug)]
pub enum SaveStreamError {
    Codec(CodecError),
    Io(io::Error),
}

impl From<CodecError> for SaveStreamError {
    fn from(value: CodecError) -> Self {
        Self::Codec(value)
    }
}

impl From<io::Error> for SaveStreamError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl fmt::Display for SaveStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Codec(error) => write!(f, "{error}"),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for SaveStreamError {}

impl Source {
    fn boundary(&self, text: usize) -> Boundary {
        let Some(checkpoints) = &self.boundaries else {
            return Boundary {
                text,
                raw: self.bom_len + text,
                state: IsoState::Ascii,
            };
        };
        let last = checkpoints.partition_point(|boundary| boundary.text <= text) - 1;
        let mut boundary = checkpoints[last];
        while boundary.text < text {
            let unit = decode_unit(
                &self.original.as_slice()[boundary.raw..],
                self.encoding,
                boundary.state,
            )
            .expect("editable source was strictly decoded");
            boundary.raw += unit.width;
            boundary.state = unit.state;
            if let Some(character) = unit.character {
                boundary.text += character.len_utf8();
            }
        }
        boundary
    }
}

fn offset_error(error: CodecError, offset: usize) -> CodecError {
    match error {
        CodecError::Unrepresentable {
            encoding,
            byte,
            character,
        } => CodecError::Unrepresentable {
            encoding,
            byte: byte + offset,
            character,
        },
        _ => error,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IsoState {
    Ascii,
    Roman,
    Kana,
    Jis,
}

impl IsoState {
    fn escape(self) -> &'static [u8] {
        match self {
            Self::Ascii => b"\x1b(B",
            Self::Roman => b"\x1b(J",
            Self::Kana => b"\x1b(I",
            Self::Jis => b"\x1b$B",
        }
    }
}

fn escape_state(escape: &[u8]) -> Option<IsoState> {
    match escape {
        b"\x1b(B" => Some(IsoState::Ascii),
        b"\x1b(J" => Some(IsoState::Roman),
        b"\x1b(I" => Some(IsoState::Kana),
        b"\x1b$B" | b"\x1b$@" => Some(IsoState::Jis),
        _ => None,
    }
}

fn attach_original(raw: &[u8], required: IsoState, current: &mut IsoState, output: &mut Vec<u8>) {
    if !raw.is_empty() && *current != required && raw.get(..3).and_then(escape_state).is_none() {
        output.extend_from_slice(required.escape());
        *current = required;
    }
}

struct Unit {
    width: usize,
    character: Option<char>,
    state: IsoState,
}

fn decode_unit(bytes: &[u8], encoding: Encoding, state: IsoState) -> Option<Unit> {
    let first = *bytes.first()?;
    let (width, character) = match encoding {
        Encoding::Ascii => (1, first.is_ascii().then_some(first as char)?),
        Encoding::Utf8 | Encoding::Utf8Bom => {
            let width = match first {
                0..=0x7f => 1,
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => return None,
            };
            (
                width,
                std::str::from_utf8(bytes.get(..width)?)
                    .ok()?
                    .chars()
                    .next()?,
            )
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            let order = if encoding == Encoding::Utf16Le {
                u16::from_le_bytes
            } else {
                u16::from_be_bytes
            };
            let word = order(bytes.get(..2)?.try_into().ok()?);
            let (scalar, width) = match word {
                0xd800..=0xdbff => {
                    let low = order(bytes.get(2..4)?.try_into().ok()?);
                    if !(0xdc00..=0xdfff).contains(&low) {
                        return None;
                    }
                    (
                        0x10000 + ((word as u32 - 0xd800) << 10) + low as u32 - 0xdc00,
                        4,
                    )
                }
                0xdc00..=0xdfff => return None,
                _ => (word as u32, 2),
            };
            (width, char::from_u32(scalar)?)
        }
        Encoding::ShiftJis | Encoding::Cp932 => decode_sjis(bytes, encoding)?,
        Encoding::EucJp => decode_euc(bytes)?,
        Encoding::Iso2022Jp => {
            if first == 0x1b {
                return Some(Unit {
                    width: 3,
                    state: escape_state(bytes.get(..3)?)?,
                    character: None,
                });
            }
            match state {
                IsoState::Ascii | IsoState::Roman
                    if first.is_ascii() && !matches!(first, 0x0e | 0x0f) =>
                {
                    let character = match (state, first) {
                        (IsoState::Roman, 0x5c) => '\u{a5}',
                        (IsoState::Roman, 0x7e) => '\u{203e}',
                        _ => first as char,
                    };
                    (1, character)
                }
                IsoState::Kana if (0x21..=0x5f).contains(&first) => {
                    (1, char::from_u32(0xff61 + first as u32 - 0x21)?)
                }
                IsoState::Jis => {
                    let second = *bytes.get(1)?;
                    if !(0x21..=0x7e).contains(&first) || !(0x21..=0x7e).contains(&second) {
                        return None;
                    }
                    (2, decode_jis0208(first - 0x20, second - 0x20)?)
                }
                _ => return None,
            }
        }
    };
    Some(Unit {
        width,
        character: Some(character),
        state,
    })
}

// The six different JIS X 0208 rows/columns whose common Windows code-page
// values differ in Unicode. The numeric coordinates are JIS kuten (1-based).
const JIS_DIFFERENCES: &[((u8, u8), char)] = &[
    ((1, 33), '\u{301c}'),
    ((1, 34), '\u{2016}'),
    ((1, 61), '\u{2212}'),
    ((1, 81), '\u{a2}'),
    ((1, 82), '\u{a3}'),
    ((2, 44), '\u{ac}'),
];

fn decode_rs(encoding: &'static encoding_rs::Encoding, bytes: &[u8]) -> Option<char> {
    let decoded = encoding.decode_without_bom_handling_and_without_replacement(bytes)?;
    let mut characters = decoded.chars();
    let character = characters.next()?;
    characters.next().is_none().then_some(character)
}

fn decode_jis0208(row: u8, column: u8) -> Option<char> {
    // Rows 9–15 and 85–94 are outside JIS X 0208's assigned row ranges.
    if !matches!(row, 1..=8 | 16..=84) || !(1..=94).contains(&column) {
        return None;
    }
    if let Some((_, character)) = JIS_DIFFERENCES.iter().find(|(at, _)| *at == (row, column)) {
        return Some(*character);
    }
    decode_rs(encoding_rs::EUC_JP, &[row + 0xa0, column + 0xa0])
}

fn decode_euc(bytes: &[u8]) -> Option<(usize, char)> {
    let first = bytes[0];
    match first {
        0..=0x7f => Some((1, first as char)),
        0x8e => {
            let second = *bytes.get(1)?;
            (0xa1..=0xdf).contains(&second).then(|| {
                (
                    2,
                    char::from_u32(0xff61 + second as u32 - 0xa1).expect("halfwidth scalar"),
                )
            })
        }
        0x8f => {
            let triple = bytes.get(..3)?;
            if !triple[1..].iter().all(|byte| (0xa1..=0xfe).contains(byte)) {
                return None;
            }
            Some((3, decode_rs(encoding_rs::EUC_JP, triple)?))
        }
        0xa1..=0xfe => {
            let second = *bytes.get(1)?;
            if !(0xa1..=0xfe).contains(&second) {
                return None;
            }
            Some((2, decode_jis0208(first - 0xa0, second - 0xa0)?))
        }
        _ => None,
    }
}

const CP932_SINGLES: &[(u8, char)] = &[
    (0x80, '\u{80}'),
    (0xa0, '\u{f8f0}'),
    (0xfd, '\u{f8f1}'),
    (0xfe, '\u{f8f2}'),
    (0xff, '\u{f8f3}'),
];

fn decode_sjis(bytes: &[u8], encoding: Encoding) -> Option<(usize, char)> {
    let first = bytes[0];
    match first {
        0..=0x7f => return Some((1, first as char)),
        0xa1..=0xdf => return Some((1, char::from_u32(0xff61 + first as u32 - 0xa1)?)),
        _ => {}
    }
    if encoding == Encoding::Cp932
        && let Some((_, character)) = CP932_SINGLES.iter().find(|(byte, _)| *byte == first)
    {
        return Some((1, *character));
    }
    if !matches!(first, 0x81..=0x9f | 0xe0..=0xfc) {
        return None;
    }
    let second = *bytes.get(1)?;
    if !matches!(second, 0x40..=0x7e | 0x80..=0xfc) {
        return None;
    }
    if encoding == Encoding::Cp932 {
        return Some((2, decode_rs(encoding_rs::SHIFT_JIS, &bytes[..2])?));
    }
    let (row, column) = sjis_kuten(first, second);
    Some((2, decode_jis0208(row, column)?))
}

/// Stack-allocated encoded bytes for a single Unicode scalar (max 3 bytes across
/// ASCII, Shift_JIS, CP932, EUC-JP [including 3-byte JIS X 0212], and ISO-2022-JP).
/// Eliminates per-character heap `Vec<u8>` allocations during encoding and validation (A-4 §3).
#[derive(Clone, Copy)]
struct EncodedChar {
    bytes: [u8; 3],
    len: u8,
}

impl EncodedChar {
    const fn one(b0: u8) -> Self {
        Self {
            bytes: [b0, 0, 0],
            len: 1,
        }
    }

    const fn two(b0: u8, b1: u8) -> Self {
        Self {
            bytes: [b0, b1, 0],
            len: 2,
        }
    }

    const fn three(b0: u8, b1: u8, b2: u8) -> Self {
        Self {
            bytes: [b0, b1, b2],
            len: 3,
        }
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
}

/// Validates whether every scalar in `text` is strictly representable in `encoding` WITHOUT
/// allocating an encoded output `Vec<u8>` (A-4 §3).
///
/// Memory profile:
/// - `Utf8` / `Utf8Bom` / `Utf16Le` / `Utf16Be` / `Ascii`: 0 heap bytes.
/// - `ShiftJis` / `Cp932` / `EucJp` / `Iso2022Jp`: 0 output buffer bytes; per-character
///   `encoding_rs` fallback allocates at most one <= 16 B transient `Cow::Owned` dropped
///   immediately per scalar. `EucJp` JIS X 0212 uses a compile-time sorted static table
///   (`crate::jis0212_table::JIS_0212_TABLE`, ~47.4 KiB in `.rodata`) via binary search
///   with **0 bytes dynamic heap allocation** on both cold and warm processes (B-A4-03).
pub fn validate_representable(text: &str, encoding: Encoding) -> Result<(), CodecError> {
    match encoding {
        Encoding::Utf8 | Encoding::Utf8Bom | Encoding::Utf16Le | Encoding::Utf16Be => Ok(()),
        Encoding::Ascii => {
            if let Some((byte, character)) = text.char_indices().find(|(_, c)| !c.is_ascii()) {
                return Err(CodecError::Unrepresentable {
                    encoding,
                    byte,
                    character,
                });
            }
            Ok(())
        }
        Encoding::Iso2022Jp => {
            for (byte, character) in text.char_indices() {
                if iso_character_stack(character).is_none() {
                    return Err(CodecError::Unrepresentable {
                        encoding,
                        byte,
                        character,
                    });
                }
            }
            Ok(())
        }
        Encoding::ShiftJis | Encoding::Cp932 | Encoding::EucJp => {
            for (byte, character) in text.char_indices() {
                if stateless_character_stack(encoding, character).is_none() {
                    return Err(CodecError::Unrepresentable {
                        encoding,
                        byte,
                        character,
                    });
                }
            }
            Ok(())
        }
    }
}

/// Applies an explicitly selected output encoding, BOM policy, and optional newline conversion.
/// The UTF-8 BOM encoding always writes its marker.
/// Writes BOM and body into a SINGLE output buffer (no dual BOM + body buffer coexistence; A-4 §3).
pub fn encode(
    text: &str,
    encoding: Encoding,
    bom: bool,
    newline: Option<LineEnding>,
) -> Result<Vec<u8>, CodecError> {
    let normalized;
    let body = if let Some(newline) = newline {
        normalized = convert_newlines(text, newline);
        normalized.as_str()
    } else {
        text
    };
    let prefix = match (encoding, bom) {
        (Encoding::Utf8Bom, _) | (Encoding::Utf8, true) => UTF8_BOM,
        (Encoding::Utf16Le, true) => UTF16_LE_BOM,
        (Encoding::Utf16Be, true) => UTF16_BE_BOM,
        _ => &[],
    };
    encode_with_prefix(body, encoding, prefix)
}

fn convert_newlines(text: &str, newline: LineEnding) -> String {
    let replacement = newline.as_str();
    let mut output = String::with_capacity(text.len());
    let mut start = 0;
    let mut breaks = text.match_indices(['\r', '\n']).peekable();
    while let Some((at, token)) = breaks.next() {
        output.push_str(&text[start..at]);
        output.push_str(replacement);
        start = at + 1;
        if token == "\r" && breaks.peek() == Some(&(start, "\n")) {
            breaks.next();
            start += 1;
        }
    }
    output.push_str(&text[start..]);
    output
}

fn encode_body(text: &str, encoding: Encoding) -> Result<Vec<u8>, CodecError> {
    encode_with_prefix(text, encoding, &[])
}

fn encode_with_prefix(
    text: &str,
    encoding: Encoding,
    prefix: &[u8],
) -> Result<Vec<u8>, CodecError> {
    match encoding {
        Encoding::Utf8 | Encoding::Utf8Bom => {
            let mut result = Vec::new();
            result.reserve_exact(prefix.len() + text.len());
            result.extend_from_slice(prefix);
            result.extend_from_slice(text.as_bytes());
            return Ok(result);
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            let utf16_units: usize = text.chars().map(char::len_utf16).sum();
            let mut result = Vec::new();
            result.reserve_exact(prefix.len() + utf16_units * 2);
            result.extend_from_slice(prefix);
            if encoding == Encoding::Utf16Le {
                for unit in text.encode_utf16() {
                    result.extend_from_slice(&unit.to_le_bytes());
                }
            } else {
                for unit in text.encode_utf16() {
                    result.extend_from_slice(&unit.to_be_bytes());
                }
            }
            return Ok(result);
        }
        _ => {}
    }

    // Two-pass exact-capacity encoding for stateful/legacy encodings:
    // Pass 1 validates every scalar & computes exact output byte length (zero output buffer);
    // Pass 2 allocates once with `reserve_exact` (zero doubling reallocations; A-4 §3).
    let mut exact_len = prefix.len();
    let mut state = IsoState::Ascii;
    for (byte, character) in text.char_indices() {
        if encoding == Encoding::Iso2022Jp {
            let Some((next, raw)) = iso_character_stack(character) else {
                return Err(CodecError::Unrepresentable {
                    encoding,
                    byte,
                    character,
                });
            };
            if state != next {
                exact_len += next.escape().len();
                state = next;
            }
            exact_len += raw.len as usize;
        } else {
            let Some(raw) = stateless_character_stack(encoding, character) else {
                return Err(CodecError::Unrepresentable {
                    encoding,
                    byte,
                    character,
                });
            };
            exact_len += raw.len as usize;
        }
    }
    if state != IsoState::Ascii {
        exact_len += IsoState::Ascii.escape().len();
    }

    let mut bytes = Vec::new();
    bytes.reserve_exact(exact_len);
    bytes.extend_from_slice(prefix);
    let mut state = IsoState::Ascii;
    for (byte, character) in text.char_indices() {
        if encoding == Encoding::Iso2022Jp {
            let Some((next, raw)) = iso_character_stack(character) else {
                return Err(CodecError::Unrepresentable {
                    encoding,
                    byte,
                    character,
                });
            };
            if state != next {
                bytes.extend_from_slice(next.escape());
                state = next;
            }
            bytes.extend_from_slice(raw.as_slice());
            continue;
        }
        let Some(raw) = stateless_character_stack(encoding, character) else {
            return Err(CodecError::Unrepresentable {
                encoding,
                byte,
                character,
            });
        };
        bytes.extend_from_slice(raw.as_slice());
    }
    if state != IsoState::Ascii {
        bytes.extend_from_slice(IsoState::Ascii.escape());
    }
    Ok(bytes)
}

fn iso_character_stack(character: char) -> Option<(IsoState, EncodedChar)> {
    match character {
        '\x0e' | '\x0f' | '\x1b' => None,
        '\u{a5}' => Some((IsoState::Roman, EncodedChar::one(0x5c))),
        '\u{203e}' => Some((IsoState::Roman, EncodedChar::one(0x7e))),
        '\u{ff61}'..='\u{ff9f}' => Some((
            IsoState::Kana,
            EncodedChar::one((character as u32 - 0xff61) as u8 + 0x21),
        )),
        c if c.is_ascii() => Some((IsoState::Ascii, EncodedChar::one(character as u8))),
        _ => {
            let (row, column) = encode_jis0208(character)?;
            Some((IsoState::Jis, EncodedChar::two(row + 0x20, column + 0x20)))
        }
    }
}

fn stateless_character_stack(encoding: Encoding, character: char) -> Option<EncodedChar> {
    if character.is_ascii() {
        return Some(EncodedChar::one(character as u8));
    }
    let mut utf8 = [0; 4];
    let text = character.encode_utf8(&mut utf8);
    if encoding == Encoding::Cp932 {
        if let Some((byte, _)) = CP932_SINGLES
            .iter()
            .find(|(_, scalar)| *scalar == character)
        {
            return Some(EncodedChar::one(*byte));
        }
        if ('\u{e000}'..='\u{e757}').contains(&character) {
            let index = character as u32 - 0xe000;
            let trail = index % 188;
            return Some(EncodedChar::two(
                (index / 188) as u8 + 0xf0,
                trail as u8 + if trail < 63 { 0x40 } else { 0x41 },
            ));
        }
        let (bytes, _, had_errors) = encoding_rs::SHIFT_JIS.encode(text);
        if had_errors || decode_sjis(&bytes, encoding).map(|(_, c)| c) != Some(character) {
            return None;
        }
        return match bytes.as_ref() {
            [b0] => Some(EncodedChar::one(*b0)),
            [b0, b1] => Some(EncodedChar::two(*b0, *b1)),
            _ => None,
        };
    }
    if encoding == Encoding::Ascii {
        return None;
    }
    if ('\u{ff61}'..='\u{ff9f}').contains(&character) {
        let kana = (character as u32 - 0xff61) as u8 + 0xa1;
        return Some(if encoding == Encoding::EucJp {
            EncodedChar::two(0x8e, kana)
        } else {
            EncodedChar::one(kana)
        });
    }
    if let Some((row, column)) = encode_jis0208(character) {
        if encoding == Encoding::EucJp {
            return Some(EncodedChar::two(row + 0xa0, column + 0xa0));
        }
        let lead = (row - 1) / 2 + if row <= 62 { 0x81 } else { 0xc1 };
        let trail = column
            + if row.is_multiple_of(2) {
                0x9e
            } else if column <= 63 {
                0x3f
            } else {
                0x40
            };
        return Some(EncodedChar::two(lead, trail));
    }
    if encoding == Encoding::EucJp {
        return crate::jis0212_table::JIS_0212_TABLE
            .binary_search_by_key(&character, |&(c, _)| c)
            .ok()
            .map(|idx| {
                let [b1, b2] = crate::jis0212_table::JIS_0212_TABLE[idx].1;
                EncodedChar::three(0x8f, b1, b2)
            });
    }
    None
}

fn encode_jis0208(character: char) -> Option<(u8, u8)> {
    if let Some((coordinate, _)) = JIS_DIFFERENCES
        .iter()
        .find(|(_, scalar)| *scalar == character)
    {
        return Some(*coordinate);
    }
    let mut utf8 = [0; 4];
    let (bytes, _, had_errors) = encoding_rs::EUC_JP.encode(character.encode_utf8(&mut utf8));
    if had_errors || bytes.len() != 2 || bytes.iter().any(|&value| value < 0xa1) {
        return None;
    }
    let pair = (bytes[0] - 0xa0, bytes[1] - 0xa0);
    (decode_jis0208(pair.0, pair.1) == Some(character)).then_some(pair)
}

#[cfg(test)]
mod jis0212_table_tests {
    use super::*;

    #[test]
    fn static_jis0212_table_is_sorted_and_matches_encoding_rs_exactly() {
        let table = crate::jis0212_table::JIS_0212_TABLE;
        assert!(table.windows(2).all(|w| w[0].0 < w[1].0));

        let mut expected = std::collections::BTreeMap::new();
        for first in 0xa1u8..=0xfe {
            for second in 0xa1u8..=0xfe {
                let bytes = [0x8f, first, second];
                if let Some(ch) = decode_rs(encoding_rs::EUC_JP, &bytes) {
                    expected.entry(ch).or_insert([first, second]);
                }
            }
        }
        assert_eq!(table.len(), expected.len());
        for (ch, bytes) in expected {
            let idx = table
                .binary_search_by_key(&ch, |&(c, _)| c)
                .expect("every JIS X 0212 char must exist in static table");
            assert_eq!(table[idx].1, bytes);
        }
    }
}

#[cfg(test)]
mod legacy_japanese_tests {
    use super::*;

    /// Phase 8-8-2: the byte scan of `legacy_japanese_equivalent` agrees with decoding
    /// every double-byte code with both decoders: for each code that both Shift_JIS and
    /// CP932 accept, the scan says "same" exactly when the two characters are equal.
    #[test]
    fn fast_equivalence_matches_unit_by_unit_decoding() {
        let mut both = 0;
        let mut different = Vec::new();
        for first in (0x81u8..=0x9f).chain(0xe0..=0xfc) {
            for second in (0x40u8..=0x7e).chain(0x80..=0xfc) {
                let code = [first, second];
                let (Some(a), Some(b)) = (
                    decode_unit(&code, Encoding::ShiftJis, IsoState::Ascii),
                    decode_unit(&code, Encoding::Cp932, IsoState::Ascii),
                ) else {
                    continue;
                };
                assert_eq!((a.width, b.width), (2, 2), "{code:02x?}");
                both += 1;
                let same = a.character == b.character;
                assert_eq!(legacy_japanese_equivalent(&code), same, "{code:02x?}");
                if !same {
                    different.push(code);
                }
            }
        }
        assert!(both > 6_000, "{both}");
        assert_eq!(different.len(), JIS_DIFFERENCES.len(), "{different:02x?}");
        // Single bytes both accept are the same character.
        for byte in (0u8..0x80).chain(0xa1..=0xdf) {
            let a = decode_unit(&[byte], Encoding::ShiftJis, IsoState::Ascii).unwrap();
            let b = decode_unit(&[byte], Encoding::Cp932, IsoState::Ascii).unwrap();
            assert_eq!(a.character, b.character);
            assert!(legacy_japanese_equivalent(&[byte]));
        }
        // Bytes the scan does not expect answer "not the same".
        for bytes in [&[0x80u8][..], &[0xa0], &[0xfd], &[0x88], &[0x88, 0x20]] {
            assert!(!legacy_japanese_equivalent(bytes), "{bytes:02x?}");
        }
    }
}

#[cfg(test)]
mod added_piece_tests {
    use super::*;
    use momiji_core::BytePos;

    fn edit(tracked: &mut TrackedText, range: Range<usize>, replacement: &str) {
        tracked
            .edit(&[TextEdit {
                range: BytePos(range.start)..BytePos(range.end),
                replacement,
            }])
            .unwrap();
    }

    #[test]
    fn typing_joins_added_pieces_and_saves_the_same_bytes() {
        for encoding in [
            Encoding::Utf8,
            Encoding::Cp932,
            Encoding::EucJp,
            Encoding::Utf16Le,
            Encoding::Iso2022Jp,
        ] {
            let mut text = "前の行\r\n後の行\r\n".to_owned();
            let raw = encode(&text, encoding, false, None).unwrap();
            let mut tracked = DecodedText::decode(raw, Some(encoding)).track();
            let mut at = text.find("後").unwrap();
            for n in 0..3_000 {
                let typed = ["a", "日", "本", "\r\n", "ｱ"][n % 5];
                edit(&mut tracked, at..at, typed);
                text.insert_str(at, typed);
                at += typed.len();
                // Backspace, and an edit elsewhere that splits what was typed.
                if n % 50 == 49 {
                    let last = text[..at].chars().next_back().unwrap().len_utf8();
                    edit(&mut tracked, at - last..at, "");
                    text.replace_range(at - last..at, "");
                    at -= last;
                }
                if n % 700 == 699 {
                    let middle = text.find("日本").unwrap() + "日".len();
                    edit(&mut tracked, middle..middle, "x");
                    text.insert(middle, 'x');
                    at += 1;
                }
            }
            assert_eq!(tracked.byte_len(), text.len());
            let saved = tracked.bytes_for_save().unwrap();
            let decoded = DecodedText::decode(saved.clone(), Some(encoding));
            assert_eq!(decoded.text(), text, "{encoding:?}");
            let mut streamed = Vec::new();
            tracked
                .stream_for_save(&mut |part: &[u8]| {
                    streamed.extend_from_slice(part);
                    Ok(())
                })
                .unwrap();
            assert_eq!(streamed, saved);
            if encoding != Encoding::Iso2022Jp {
                assert_eq!(
                    saved,
                    encode(&text, encoding, false, None).unwrap(),
                    "{encoding:?}"
                );
                assert!(tracked.pieces.len() < 40, "{}", tracked.pieces.len());
            }
        }
    }
}
