//! Position mapping across an edit.
//!
//! Port of hermes `agent/lsp/range_shift.py`: a line-level shift map from the
//! baseline text to the post-edit text, used to drop pre-existing diagnostics
//! from an edit's verdict.

/// One changed region: baseline `[start, end)` replaced by `replacement` lines
/// in the edited text.
#[derive(Debug, Clone)]
pub struct LineShift {
    pub base_start: usize,
    pub base_end: usize,
    pub new_start: usize,
    pub new_line_count: usize,
}

/// Build a shift map from `baseline` to `edited` (both line-split).
pub fn build_line_shift(baseline: &str, edited: &str) -> Vec<LineShift> {
    let a: Vec<&str> = baseline.lines().collect();
    let b: Vec<&str> = edited.lines().collect();
    // Trim common prefix/suffix; the middle is one changed region.
    let mut pre = 0usize;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    let mut suf = 0usize;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf] {
        suf += 1;
    }
    vec![LineShift {
        base_start: pre,
        base_end: a.len() - suf,
        new_start: pre,
        new_line_count: b.len() - suf - pre,
    }]
}

/// Map a baseline diagnostic line through the shift map.
pub fn shift_line(shifts: &[LineShift], line: u64) -> Option<u64> {
    let line = line as usize;
    for s in shifts {
        if line >= s.base_start && line < s.base_end {
            // Inside the replaced region: no stable position in the edited text.
            return None;
        }
        if line >= s.base_end {
            return Some((line - s.base_end + s.new_start + s.new_line_count) as u64);
        }
    }
    Some(line as u64)
}

/// Drop from `edited` diagnostics whose shifted baseline position matches.
pub fn shift_baseline(baseline_diags: &[super::noise::Diagnostic], shifts: &[LineShift]) -> Vec<super::noise::Diagnostic> {
    baseline_diags
        .iter()
        .filter_map(|d| {
            let line = super::noise::line_of(d.range.as_ref());
            shift_line(shifts, line).map(|new_line| {
                let mut nd = d.clone();
                if let Some(r) = nd.range.as_mut() {
                    if let Some(start) = r.get_mut("start").and_then(|s| s.as_object_mut()) {
                        start.insert("line".into(), serde_json::json!(new_line));
                    }
                }
                nd
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_text_yields_no_change() {
        let shifts = build_line_shift("a\nb\nc", "a\nb\nc");
        assert_eq!(shifts.len(), 1);
        assert_eq!(shifts[0].base_start, 3);
        assert_eq!(shifts[0].base_end, 3);
    }

    #[test]
    fn insertion_shifts_following_lines() {
        // Insert one line after line 0: baseline line 1 becomes edited line 2.
        let shifts = build_line_shift("a\nb\nc", "a\nX\nb\nc");
        assert_eq!(shift_line(&shifts, 1), Some(2));
        assert_eq!(shift_line(&shifts, 0), Some(0));
    }

    #[test]
    fn deletion_pulls_up() {
        let shifts = build_line_shift("a\nb\nc", "a\nc");
        assert_eq!(shift_line(&shifts, 2), Some(1));
        // line 1 was deleted
        assert_eq!(shift_line(&shifts, 1), None);
    }

    #[test]
    fn edit_in_place_region_drops() {
        let shifts = build_line_shift("a\nb\nc", "a\nB\nc");
        assert_eq!(shift_line(&shifts, 1), None);
        assert_eq!(shift_line(&shifts, 2), Some(2));
    }
}
