//! Deletions whose target the shell would still have to work out: `rm "$dir"`, `rm $(cat list)`, `rm *.log`.
//!
//! Claude Code's own check cannot tell what such a command removes, so it stops it. Asking for the literal path
//! first saves that round. This only ever says no, and only when the whole command was understood: whatever is
//! unclear here (a here-document, a function, a script for another shell) is left to Claude Code's check.

use std::{iter::Peekable, str::Chars};

const MAX_DEPTH: usize = 8;

/// Whether the command runs `rm` or `rmdir` on a variable, a command's output or a file pattern.
pub(super) fn unresolved(command: &str) -> bool {
    scan(&mut command.chars().peekable(), false, 0).unwrap_or(false)
}

#[derive(Default)]
struct Word {
    /// The word without its quotes. A `$` stands where the shell puts something in.
    text: String,
    expands: bool,
}

/// One simple command as it is read.
#[derive(Default)]
struct Step {
    words: Vec<Word>,
    word: Option<Word>,
    /// The next word is the file of a redirection, not an argument.
    redirect: bool,
}

impl Step {
    fn word(&mut self) -> &mut Word {
        self.word.get_or_insert_default()
    }

    fn end_word(&mut self) {
        if let Some(word) = self.word.take()
            && !std::mem::take(&mut self.redirect)
        {
            self.words.push(word);
        }
    }

    fn is_empty(&self) -> bool {
        self.words.is_empty() && self.word.is_none()
    }

    /// Ends the command and says whether it was such a deletion.
    fn end(&mut self) -> bool {
        self.end_word();
        self.redirect = false;
        deletes_unresolved(&std::mem::take(&mut self.words))
    }
}

/// Reads commands to the end, or to the `)` that closes them. `None` when something is not understood.
fn scan(chars: &mut Peekable<Chars<'_>>, inside: bool, depth: usize) -> Option<bool> {
    if depth > MAX_DEPTH {
        return None;
    }
    let mut found = false;
    let mut step = Step::default();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => step.end_word(),
            '\n' | ';' | '|' => found |= step.end(),
            // `&>` sends both outputs to a file.
            '&' if chars.peek() == Some(&'>') => step.end_word(),
            '&' => found |= step.end(),
            '>' => {
                step.end_word();
                if chars.peek() == Some(&'(') {
                    return None;
                }
                chars.next_if(|next| matches!(next, '>' | '|' | '&'));
                step.redirect = true;
            }
            '<' => {
                step.end_word();
                if matches!(chars.peek(), Some('<' | '(')) {
                    return None;
                }
                chars.next_if_eq(&'&');
                step.redirect = true;
            }
            // Elsewhere this makes a function, a list or a pattern.
            '(' if step.is_empty() => found |= scan(chars, true, depth + 1)?,
            '(' => return None,
            ')' => return inside.then(|| found | step.end()),
            '#' if step.word.is_none() => while chars.next_if(|next| *next != '\n').is_some() {},
            '\'' => {
                let word = step.word();
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => word.text.push(c),
                    }
                }
            }
            '"' => found |= double_quoted(chars, step.word(), depth)?,
            '\\' => match chars.next()? {
                '\n' => {}
                c => step.word().text.push(c),
            },
            '`' => backquoted(chars, step.word())?,
            '$' => found |= dollar(chars, step.word(), false, depth)?,
            '*' | '?' | '[' => {
                let word = step.word();
                word.text.push(c);
                word.expands = true;
            }
            c => step.word().text.push(c),
        }
    }
    (!inside).then(|| found | step.end())
}

fn double_quoted(chars: &mut Peekable<Chars<'_>>, word: &mut Word, depth: usize) -> Option<bool> {
    let mut found = false;
    loop {
        match chars.next()? {
            '"' => return Some(found),
            '\\' => match chars.next()? {
                '\n' => {}
                c @ ('$' | '`' | '"' | '\\') => word.text.push(c),
                c => word.text.extend(['\\', c]),
            },
            '`' => backquoted(chars, word)?,
            '$' => found |= dollar(chars, word, true, depth)?,
            c => word.text.push(c),
        }
    }
}

fn backquoted(chars: &mut Peekable<Chars<'_>>, word: &mut Word) -> Option<()> {
    loop {
        match chars.next()? {
            '`' => break,
            '\\' => {
                chars.next()?;
            }
            _ => {}
        }
    }
    word.text.push('$');
    word.expands = true;
    Some(())
}

/// What a `$` stands for. A command inside `$(…)` is read too, and the answer is about that one.
fn dollar(chars: &mut Peekable<Chars<'_>>, word: &mut Word, quoted: bool, depth: usize) -> Option<bool> {
    let mut found = false;
    match chars.peek().copied() {
        Some('(') => {
            chars.next();
            found = scan(chars, true, depth + 1)?;
        }
        Some('{') => {
            chars.next();
            let mut open = 1;
            while open > 0 {
                match chars.next()? {
                    '{' => open += 1,
                    '}' => open -= 1,
                    '\'' | '"' | '`' | '\\' | '(' => return None,
                    _ => {}
                }
            }
        }
        Some(c) if c.is_ascii_alphanumeric() || "_@*#?$!-".contains(c) => {
            chars.next();
        }
        // `$'…'` and `$"…"` have rules of their own.
        Some('\'' | '"') if !quoted => return None,
        _ => {
            word.text.push('$');
            return Some(false);
        }
    }
    word.text.push('$');
    word.expands = true;
    Some(found)
}

fn deletes_unresolved(words: &[Word]) -> bool {
    let mut words = words.iter();
    let mut wrapped = false;
    let name = loop {
        let Some(word) = words.next() else { return false };
        match word.text.as_str() {
            text if assigns(text) => {}
            _ if word.expands => return false,
            "if" | "then" | "elif" | "else" | "while" | "until" | "do" | "!" | "{" | "time" => {}
            "sudo" | "command" | "exec" | "env" | "nohup" => wrapped = true,
            // `command -v rm` only looks the program up.
            "-v" | "-V" if wrapped => return false,
            text if wrapped && text.starts_with('-') => {}
            text => break text,
        }
    };
    matches!(name, "rm" | "rmdir" | "/bin/rm" | "/bin/rmdir" | "/usr/bin/rm" | "/usr/bin/rmdir")
        && words.any(|word| word.expands)
}

/// `NAME=value` before a command.
fn assigns(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

#[cfg(test)]
mod tests {
    use super::unresolved;

    #[test]
    fn a_deletion_of_a_variable_an_output_or_a_pattern_needs_its_literal_path() {
        for command in [
            "rm $FILE",
            "rm -rf \"$DIR\"",
            "rm -rf \"${TMPDIR:-/tmp}/build\"",
            "rm -rf ${A:-${B}}",
            "rm -- \"$1\"",
            "rm \"$(cat list)\"",
            "rm $(git ls-files -o)",
            "rm `cat list`",
            "rm \"`cat list`\"",
            "rm *.log",
            "rm -f build/?.o",
            "rm /tmp/file[12]",
            "rmdir \"$DIR\"",
            "/bin/rm -f $FILE",
            "\\rm -f $FILE",
            "sudo -n rm $FILE",
            "command rm $FILE",
            "FOO=1 rm $FILE",
            "D=/tmp/x; rm -rf $D",
            "D=$(mktemp -d) && cp a \"$D\" && rm -rf \"$D\"",
            "cd /tmp && rm *.log",
            "ls\nrm *.log",
            "for f in a b; do rm \"$f\"; done",
            "if [ -f \"$F\" ]; then rm \"$F\"; fi",
            "{ rm $FILE; }",
            "(cd /tmp && rm $FILE)",
            "echo \"$(rm $FILE)\"",
            "X=$(rm $FILE)",
            "rm $FILE 2>/dev/null",
            "rm 2>&1 $FILE",
            "rm &>/dev/null $FILE",
            "rm a.txt # first\nrm $FILE",
            "rm a\\\n $FILE",
        ] {
            assert!(unresolved(command), "{command}");
        }
    }

    #[test]
    fn literal_deletions_and_other_programs_go_on_to_claudes_own_check() {
        for command in [
            "rm /tmp/a.txt",
            "rm -rf /tmp/build",
            "rm '/tmp/a*b' \"/tmp/c?d\" /tmp/e\\[f",
            "rm '$FILE'",
            "rm \"\\$FILE\"",
            "rm /tmp/cost$",
            "rm /tmp/a.txt; echo $?",
            "rm /tmp/a.txt && ls *.log",
            "rm /tmp/a.txt > \"$LOG\"",
            "rm /tmp/a.txt 2>$LOG",
            "rm /tmp/a.txt # not $FILE",
            "echo rm $FILE",
            "echo \"rm $FILE\"",
            "git rm *.txt",
            "git commit -m \"rm *\"",
            "docker run --rm $IMAGE",
            "command -v rm $FILE",
            "ls *.log",
            "$RM $FILE",
            "rmtool $FILE",
            "",
        ] {
            assert!(!unresolved(command), "{command}");
        }
    }

    #[test]
    fn a_command_that_is_not_fully_understood_is_left_to_claudes_own_check() {
        for command in [
            "cat <<EOF\nrm $FILE\nEOF",
            "rm $FILE <<< yes",
            "clean() { rm $1; }",
            "files=(a b); rm $FILE",
            "case $X in a) rm $FILE;; esac",
            "diff <(ls a) b; rm $FILE",
            "rm $'a\\nb' $FILE",
            "rm \"$FILE",
            "rm '$FILE",
            "(rm $FILE",
            "rm $FILE)",
            "rm ${FILE",
            "rm ${FILE:-\"a b\"}",
            "bash -c 'rm $FILE'",
            "ssh host 'rm *.log'",
            "sudo -u \"$USER\" rm $FILE",
        ] {
            assert!(!unresolved(command), "{command}");
        }
        let deep = format!("{}rm $FILE{}", "$(".repeat(40), ")".repeat(40));
        assert!(!unresolved(&deep));
    }
}
