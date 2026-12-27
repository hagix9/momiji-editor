// SPDX-License-Identifier: Apache-2.0

//! The four-character code. It is a pairing code, not a strong password: what protects it is
//! that every guess needs a live connection and that guesses are counted ([`crate::guard`]).

use std::fmt;

use zeroize::Zeroizing;

pub const CODE_LENGTH: usize = 4;
const ALPHABET: &[u8; 36] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

#[derive(Clone)]
pub struct ShareCode(Zeroizing<String>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodeError {
    Empty,
    Length,
    Character,
}

impl ShareCode {
    /// Letters and digits; case does not matter; full-width forms become half-width.
    pub fn parse(input: &str) -> Result<Self, CodeError> {
        let mut code = Zeroizing::new(String::with_capacity(CODE_LENGTH));
        let mut length = 0;
        for c in input.trim().chars() {
            let c = match c {
                '\u{ff01}'..='\u{ff5e}' => {
                    char::from_u32(c as u32 - 0xfee0).ok_or(CodeError::Character)?
                }
                _ => c,
            };
            if !c.is_ascii_alphanumeric() {
                return Err(CodeError::Character);
            }
            length += 1;
            if length <= CODE_LENGTH {
                code.push(c.to_ascii_uppercase());
            }
        }
        match length {
            0 => Err(CodeError::Empty),
            CODE_LENGTH => Ok(Self(code)),
            _ => Err(CodeError::Length),
        }
    }

    /// A code from the system's random numbers, without bias.
    pub fn random() -> Result<Self, getrandom::Error> {
        let mut code = Zeroizing::new(String::with_capacity(CODE_LENGTH));
        while code.len() < CODE_LENGTH {
            let mut byte = [0u8; 1];
            getrandom::fill(&mut byte)?;
            // 252 is the largest multiple of 36 that fits in a byte.
            if byte[0] < 252 {
                code.push(char::from(ALPHABET[usize::from(byte[0] % 36)]));
            }
        }
        Ok(Self(code))
    }

    /// For the input field only. Never log it.
    pub fn reveal(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ShareCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ShareCode(****)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forms_of_one_code_are_equal() {
        for input in ["a1b2", "A1B2", "ａ１ｂ２", " a1B2 "] {
            assert_eq!(ShareCode::parse(input).unwrap().reveal(), "A1B2");
        }
    }

    #[test]
    fn other_input_is_refused_and_never_printed() {
        for (input, error) in [
            ("", CodeError::Empty),
            ("  ", CodeError::Empty),
            ("abc", CodeError::Length),
            ("abcde", CodeError::Length),
            ("ab c", CodeError::Character),
            ("もみじ1", CodeError::Character),
            ("ab-1", CodeError::Character),
        ] {
            assert_eq!(ShareCode::parse(input).unwrap_err(), error, "{input:?}");
        }
        let shown = format!("{:?}", ShareCode::parse("q7x9").unwrap());
        assert!(!shown.to_uppercase().contains("Q7X9"));
    }

    #[test]
    fn random_codes_are_valid_and_differ() {
        let codes: std::collections::HashSet<String> = (0..64)
            .map(|_| ShareCode::random().unwrap().reveal().to_owned())
            .collect();
        assert!(codes.len() > 60);
        assert!(codes.iter().all(|c| ShareCode::parse(c).is_ok()));
    }
}
