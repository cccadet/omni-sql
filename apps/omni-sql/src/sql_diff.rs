//! Line comparison of two SQL texts, as the unified patch the diff viewer reads.

/// Above this many line pairs the changed block is shown as fully replaced.
const MAX_PAIRS: usize = 4_000_000;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Same,
    Removed,
    Added,
}

pub struct SqlDiff {
    /// One hunk with every line, so unchanged ranges can be unfolded.
    pub patch: String,
    pub removed: usize,
    pub added: usize,
    /// Lines the side-by-side view needs when nothing is folded.
    pub rows: usize,
}

/// `None` when no line differs (equal, or only line endings changed).
pub fn compare(before: &str, after: &str) -> Option<SqlDiff> {
    let (a, b): (Vec<&str>, Vec<&str>) = (before.lines().collect(), after.lines().collect());
    let lines = diff_lines(&a, &b);
    let count = |kind| lines.iter().filter(|(k, _)| *k == kind).count();
    let (removed, added) = (count(Kind::Removed), count(Kind::Added));
    if removed + added == 0 {
        return None;
    }
    let start = |n: usize| usize::from(n > 0);
    let mut patch = format!("--- a/query.sql\n+++ b/query.sql\n@@ -{},{} +{},{} @@\n", start(a.len()), a.len(), start(b.len()), b.len());
    let (mut rows, mut gone, mut new) = (0, 0, 0);
    for (kind, text) in &lines {
        let sign = match kind {
            Kind::Same => {
                rows += 1 + std::cmp::max(gone, new);
                (gone, new) = (0, 0);
                ' '
            }
            Kind::Removed => {
                gone += 1;
                '-'
            }
            Kind::Added => {
                new += 1;
                '+'
            }
        };
        patch.push(sign);
        patch.push_str(text);
        patch.push('\n');
    }
    Some(SqlDiff { patch, removed, added, rows: rows + std::cmp::max(gone, new) })
}

/// Longest common subsequence, after setting the equal ends aside.
fn diff_lines<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<(Kind, &'a str)> {
    let head = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let tail = a[head..].iter().rev().zip(b[head..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (x, y) = (&a[head..a.len() - tail], &b[head..b.len() - tail]);
    let mut out: Vec<_> = a[..head].iter().map(|l| (Kind::Same, *l)).collect();
    let (mut i, mut j) = (0, 0);
    if x.len().saturating_mul(y.len()) <= MAX_PAIRS {
        let width = y.len() + 1;
        let mut common = vec![0u32; (x.len() + 1) * width];
        for i in (0..x.len()).rev() {
            for j in (0..y.len()).rev() {
                common[i * width + j] = if x[i] == y[j] {
                    common[(i + 1) * width + j + 1] + 1
                } else {
                    common[(i + 1) * width + j].max(common[i * width + j + 1])
                };
            }
        }
        while i < x.len() && j < y.len() {
            if x[i] == y[j] {
                out.push((Kind::Same, x[i]));
                i += 1;
                j += 1;
            } else if common[(i + 1) * width + j] >= common[i * width + j + 1] {
                out.push((Kind::Removed, x[i]));
                i += 1;
            } else {
                out.push((Kind::Added, y[j]));
                j += 1;
            }
        }
    }
    out.extend(x[i..].iter().map(|l| (Kind::Removed, *l)));
    out.extend(y[j..].iter().map(|l| (Kind::Added, *l)));
    out.extend(a[a.len() - tail..].iter().map(|l| (Kind::Same, *l)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::component::diff::{DiffFile, DiffSide};

    /// The viewer must show exactly the two texts: what it hides or
    /// misreads would be approved unseen.
    fn check(before: &str, after: &str, removed: usize, added: usize) {
        let d = compare(before, after).expect("a difference");
        assert_eq!((d.removed, d.added), (removed, added), "{before:?} → {after:?}");
        let files = DiffFile::parse(&d.patch).expect("a patch the viewer reads");
        assert_eq!(files.len(), 1);
        assert_eq!((files[0].deletions(), files[0].additions()), (removed, added));
        for (side, text) in [(DiffSide::Original, before), (DiffSide::Modified, after)] {
            let mut shown: Vec<(usize, String)> =
                files[0].source_lines().filter(|(p, _)| p.side() == side).map(|(p, l)| (p.line(), l.trim_end_matches('\n').to_string())).collect();
            shown.sort();
            let expected: Vec<(usize, String)> = text.lines().enumerate().map(|(i, l)| (i + 1, l.to_string())).collect();
            // An unchanged line may be listed for one side only.
            if shown.len() == expected.len() {
                assert_eq!(shown, expected);
            } else {
                assert!(shown.iter().all(|l| expected.contains(l)), "{shown:?} not in {expected:?}");
            }
        }
    }

    #[test]
    fn the_viewer_reads_back_both_texts() {
        check("SELECT a\nFROM t\nORDER BY a;", "SELECT a, b\nFROM t\nWHERE a > 1\nORDER BY a DESC;", 2, 3);
        // SQL comments and operators look like patch headers once signed.
        check("-- old\n-- a/x\nSELECT 1", "++ b/x\nSELECT 1\n-- new", 2, 2);
        check("SELECT 1\n@@ -1 +1 @@", "SELECT 1\n\\ No newline at end of file", 1, 1);
        check("", "SELECT 1\nFROM t", 0, 2);
        check("SELECT 1\n\n", "", 2, 0);
        check("SELECT 1\r\nFROM t", "SELECT 1\nFROM u", 1, 1);
    }

    #[test]
    fn equal_lines_are_no_difference() {
        assert!(compare("SELECT 1\r\nFROM t\r\n", "SELECT 1\nFROM t").is_none());
        assert!(compare("", "").is_none());
    }

    #[test]
    fn a_huge_rewrite_is_a_full_replacement() {
        let text = |c: char| (0..3000).map(|i| format!("{c}{i}\n")).collect::<String>();
        let d = compare(&format!("SELECT\n{}", text('a')), &format!("SELECT\n{}", text('b'))).unwrap();
        assert_eq!((d.removed, d.added, d.rows), (3000, 3000, 3001));
    }
}
