//! Plain text for status messages exposed to terminal clients.

#[must_use]
pub(crate) fn display_text(text: &str) -> String {
    let (mut out, mut cs) = (String::with_capacity(text.len()), text.chars().peekable());
    while let Some(ch) = cs.next() {
        match ch {
            '\u{1b}' => match cs.next() {
                Some('[') => {
                    let _ = cs.by_ref().find(|n| ('\u{40}'..='\u{7e}').contains(n));
                }
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    while let Some(n) = cs.next() {
                        if matches!(n, '\u{7}' | '\u{9c}') {
                            break;
                        }
                        if n == '\u{1b}' {
                            let _ = cs.next_if_eq(&'\\');
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\n' | '\t' => out.push(ch),
            c if !c.is_control() => out.push(c),
            _ => {}
        }
    }
    out
}
