//! Heredoc bodies in shell gate programs.

/// Split a shell program into the lines the shell runs as commands and the
/// heredoc body lines (`cmd <<EOF`, `<<'EOF'`, `<<-EOF`). A body reaches its
/// command as stdin data: it never contains commands of this shell, and the
/// program it feeds (PHP, SQL, a fixture) has its own syntax. Terminator
/// lines belong to neither part.
pub(crate) fn split_heredocs(program: &str) -> (String, Vec<&str>) {
    let mut shell = Vec::new();
    let mut bodies = Vec::new();
    let mut pending = std::collections::VecDeque::<(String, bool)>::new();
    for line in program.lines() {
        if let Some((delimiter, strip_tabs)) = pending.front() {
            let candidate = if *strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if candidate == delimiter {
                pending.pop_front();
            } else {
                bodies.push(line);
            }
            continue;
        }
        shell.push(line);
        pending.extend(heredoc_delimiters(line));
    }
    (shell.join("\n"), bodies)
}

/// Delimiters of the heredocs a command line opens, in order, with whether
/// `<<-` strips leading tabs from body lines. Operators inside quotes,
/// comments, and `(( ))` arithmetic are not redirections; `<<<` is a
/// here-string with no body.
fn heredoc_delimiters(line: &str) -> Vec<(String, bool)> {
    let chars: Vec<char> = line.chars().collect();
    let mut delimiters = Vec::new();
    let mut quote = None;
    let mut arithmetic = 0usize;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if let Some(q) = quote {
            if ch == '\\' && q == '"' {
                index += 1;
            } else if ch == q {
                quote = None;
            }
            index += 1;
            continue;
        }
        match ch {
            '\\' => index += 1,
            '\'' | '"' => quote = Some(ch),
            '#' if index == 0 || chars[index - 1].is_whitespace() => break,
            '(' if chars.get(index + 1) == Some(&'(') => {
                arithmetic += 1;
                index += 1;
            }
            ')' if arithmetic > 0 && chars.get(index + 1) == Some(&')') => {
                arithmetic -= 1;
                index += 1;
            }
            '<' if arithmetic == 0 && chars.get(index + 1) == Some(&'<') => {
                if chars.get(index + 2) == Some(&'<') {
                    index += 3;
                    continue;
                }
                index += 2;
                let strip_tabs = chars.get(index) == Some(&'-');
                if strip_tabs {
                    index += 1;
                }
                while chars.get(index).is_some_and(|c| *c == ' ' || *c == '\t') {
                    index += 1;
                }
                let (delimiter, next) = heredoc_word(&chars, index);
                if !delimiter.is_empty() {
                    delimiters.push((delimiter, strip_tabs));
                }
                index = next;
                continue;
            }
            _ => {}
        }
        index += 1;
    }
    delimiters
}

/// The delimiter word after `<<`, with shell quote removal applied.
fn heredoc_word(chars: &[char], mut index: usize) -> (String, usize) {
    let mut word = String::new();
    let mut quote = None;
    while let Some(&ch) = chars.get(index) {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => word.push(ch),
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch == '\\' => {
                index += 1;
                if let Some(&escaped) = chars.get(index) {
                    word.push(escaped);
                }
            }
            None if ch.is_whitespace() || ";|&<>()".contains(ch) => break,
            None => word.push(ch),
        }
        index += 1;
    }
    (word, index)
}

#[cfg(test)]
mod tests {
    use super::split_heredocs;

    #[test]
    fn heredoc_bodies_are_split_from_the_commands_that_run() {
        for (program, shell, bodies) in [
            (
                "php <<'PHP'\n<?php\n// comment\nPHP\necho done",
                "php <<'PHP'\necho done",
                vec!["<?php", "// comment"],
            ),
            ("cat <<EOF >out\n/a\nEOF", "cat <<EOF >out", vec!["/a"]),
            (
                "cat <<-\"X\"\n\tbody\n\tX\nls",
                "cat <<-\"X\"\nls",
                vec!["\tbody"],
            ),
            ("cat <<A <<\\B\na\nA\nb\nB", "cat <<A <<\\B", vec!["a", "b"]),
            // Not heredocs: here-strings, quoted or commented operators, shifts.
            ("grep x <<< \"$v\"\nls", "grep x <<< \"$v\"\nls", vec![]),
            ("echo 'a << b'\nls", "echo 'a << b'\nls", vec![]),
            ("ls # see <<EOF\nls", "ls # see <<EOF\nls", vec![]),
            ("echo $(( 1 << 2 ))\nls", "echo $(( 1 << 2 ))\nls", vec![]),
        ] {
            let (actual_shell, actual_bodies) = split_heredocs(program);
            assert_eq!(actual_shell, shell, "{program}");
            assert_eq!(actual_bodies, bodies, "{program}");
        }
    }
}
