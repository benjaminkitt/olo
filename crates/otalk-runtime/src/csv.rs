//! CSV and TSV parsing and writing, supporting comma, semicolon, and tab delimiters.

/// Detect the field delimiter (tab, semicolon, or comma). Prefers a delimiter that appears the same
/// non-zero number of times on every sampled row (ignoring characters like the comma in "1,5");
/// otherwise picks the most frequent one on the first row.
fn between(text: &str) -> char {
    const ROWS: usize = 10;
    let mut quoted = false;
    let mut counts = vec![[0usize; 3]];
    for c in text.chars() {
        match c {
            '"' => quoted = !quoted,
            '\n' if !quoted && counts.len() == ROWS => break,
            '\n' if !quoted => counts.push([0; 3]),
            c if !quoted => {
                if let Some(n) = SIGNS.iter().position(|s| *s == c) {
                    counts.last_mut().expect("a row")[n] += 1;
                }
            }
            _ => {}
        }
    }
    // Drop the last row, which may be empty (after a trailing newline) or truncated.
    counts.truncate((counts.len() - 1).max(1));
    let first = counts[0];
    let everywhere = |n: usize| counts.len() > 1 && first[n] > 0 && counts.iter().all(|c| c[n] == first[n]);
    let sure = (0..3).find(|n| everywhere(*n));
    let most = || (0..3).rev().max_by_key(|n| first[*n]).filter(|n| first[*n] > 0);
    sure.or_else(most).map_or(',', |n| SIGNS[n])
}

/// Candidate delimiters in tie-breaking order (earlier wins on equal counts).
const SIGNS: [char; 3] = ['\t', ';', ','];

pub fn read(text: &str) -> Vec<Vec<String>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let by = between(text);
    let (mut rows, mut row, mut one) = (Vec::new(), Vec::new(), String::new());
    let (mut quoted, mut any) = (false, false);
    let mut all = text.chars().peekable();
    while let Some(c) = all.next() {
        any = true;
        match c {
            '"' if quoted && all.peek() == Some(&'"') => {
                all.next();
                one.push('"');
            }
            '"' if quoted => quoted = false,
            c if quoted => one.push(c),
            '"' if one.trim().is_empty() => {
                one.clear();
                quoted = true;
            }
            '\r' if all.peek() == Some(&'\n') => {}
            '\n' => {
                row.push(std::mem::take(&mut one));
                rows.push(std::mem::take(&mut row));
                any = false;
            }
            c if c == by => row.push(std::mem::take(&mut one)),
            c => one.push(c),
        }
    }
    if any {
        row.push(one);
        rows.push(row);
    }
    rows
}

pub fn write<'a>(rows: impl IntoIterator<Item = Vec<&'a str>>, by: &str) -> String {
    let mut out = String::new();
    for row in rows {
        for (n, f) in row.into_iter().enumerate() {
            if n > 0 {
                out.push_str(by);
            }
            if f.contains(by) || f.contains(['"', '\n', '\r']) || f.starts_with(char::is_whitespace) || f.ends_with(char::is_whitespace) {
                out.push('"');
                out.push_str(&f.replace('"', "\"\""));
                out.push('"');
            } else {
                out.push_str(f);
            }
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_go_into_a_text_and_back() {
        let rows = read("\u{feff}Name;Says\r\n\"Winter; Ada\";\"She said \"\"yes\"\"\ntwice\"\r\n;\n");
        assert_eq!(rows, [vec!["Name", "Says"], vec!["Winter; Ada", "She said \"yes\"\ntwice"], vec!["", ""]]);
        for by in [",", ";", "\t"] {
            let text = write(rows.iter().map(|r| r.iter().map(String::as_str).collect()), by);
            assert_eq!(read(&text), rows, "{text}");
        }
        assert_eq!(read("a\tb, c\n1\t2"), [vec!["a", "b, c"], vec!["1", "2"]]);
        assert_eq!(read("Sum;Where\n1,50;Port\n2,20;Quay\n")[1], ["1,50", "Port"]);
        assert_eq!(read("1,5;2,5\n3,5;4,5\n")[0], ["1,5", "2,5"]);
        assert_eq!((read(""), read("one")), (Vec::<Vec<String>>::new(), vec![vec!["one".to_string()]]));
    }
}
