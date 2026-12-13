//! The fuzzy-alignment scoring kernel shared by the TUI selector
//! (`pir_tui::fuzzy`) and session search (`session_manager::search`).
//!
//! Both front ends implement the upstream `fuzzyMatch` / `scorePositions`
//! contract: consecutive matches are rewarded, gaps penalized, word boundaries
//! rewarded and later matches slightly penalized. They used to hold one copy
//! each, which is how the byte fast path drifted — see [`score_positions_bytes`].

/// Whether `previous` ends a word (upstream `isWordBoundary`).
pub fn is_word_boundary(previous: char) -> bool {
    previous.is_whitespace() || matches!(previous, '-' | '_' | '.' | '/' | ':')
}

/// ASCII counterpart of [`is_word_boundary`], for the byte fast path.
///
/// `char::is_whitespace` includes the vertical tab (0x0B) on ASCII input while
/// `u8::is_ascii_whitespace` does not, so the vertical tab is spelled out to
/// keep the byte path bit-for-bit identical to the char path.
pub fn is_word_boundary_byte(previous: u8) -> bool {
    previous.is_ascii_whitespace()
        || previous == 0x0B
        || matches!(previous, b'-' | b'_' | b'.' | b'/' | b':')
}

/// Score one alignment (upstream `scorePositions`).
pub fn score_positions(text: &[char], positions: &[usize]) -> f64 {
    let mut score = 0.0f64;
    let mut last_match: Option<usize> = None;
    let mut consecutive = 0i64;
    for &index in positions {
        match last_match {
            Some(previous) if previous + 1 == index => {
                consecutive += 1;
                score -= (consecutive * 5) as f64;
            }
            _ => {
                consecutive = 0;
                if let Some(previous) = last_match {
                    score += ((index - previous - 1) * 2) as f64;
                }
            }
        }
        if index == 0 || is_word_boundary(text[index - 1]) {
            score -= 10.0;
        }
        score += index as f64 * 0.1;
        last_match = Some(index);
    }
    score
}

/// ASCII counterpart of [`score_positions`]: byte indices are char indices for
/// ASCII text, so the score is bit-for-bit the same as the char version.
pub fn score_positions_bytes(text: &[u8], positions: &[usize]) -> f64 {
    let mut score = 0.0f64;
    let mut last_match: Option<usize> = None;
    let mut consecutive = 0i64;
    for &index in positions {
        match last_match {
            Some(previous) if previous + 1 == index => {
                consecutive += 1;
                score -= (consecutive * 5) as f64;
            }
            _ => {
                consecutive = 0;
                if let Some(previous) = last_match {
                    score += ((index - previous - 1) * 2) as f64;
                }
            }
        }
        if index == 0 || is_word_boundary_byte(text[index - 1]) {
            score -= 10.0;
        }
        score += index as f64 * 0.1;
        last_match = Some(index);
    }
    score
}
