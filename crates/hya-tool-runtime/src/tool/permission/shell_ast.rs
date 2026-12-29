//! Bash command analysis for permission rules on the `brush-parser` syntax tree.
//!
//! Two tracks read the same parse. The literal track decides whether prefix
//! `allow` rules may apply: only plain simple commands joined by `;`, `&&`,
//! `||`, `|`, or newlines whose words are literal text. The extraction track
//! walks the whole tree, including nested substitutions and expanding
//! here-documents, and collects the static commands for `deny` and `ask` rules.
//!
//! Extraction covers a practical subset of Bash, parsed with extglob off as
//! `bash -c` starts. Input outside it is unanalyzable, which fails closed: text
//! that does not parse or exceeds the limits below, `shopt`, `coproc`, and
//! syntax where Bash and `brush-parser` are known to read different commands.
//! Without a sandbox, `deny` rules guard against accidental commands; they are
//! no boundary against obfuscated syntax, differences between Bash versions,
//! or commands built at run time (`$cmd`, `eval`, scripts).

use brush_parser::{
    ParserOptions, Token, ast, parse_tokens, uncached_tokenize_str,
    word::{self, DoubleQuotedTextKind, Parameter, ParameterExpr, WordPiece, WordPieceWithSource},
};

const MAX_SHELL_BYTES: usize = 64 * 1024;
/// Nested parses: substitutions, parameter words, arithmetic.
const MAX_SHELL_DEPTH: usize = 16;
const MAX_SHELL_NODES: usize = 4096;
/// All parses of one command, so that work cannot multiply with nesting.
const MAX_PARSES: usize = 64;
/// Bytes parsed across all parses: the largest command and one full reparse.
const MAX_PARSED_BYTES: usize = 2 * MAX_SHELL_BYTES;
/// Bytes read by word parsers across one command: each nested `${`, `$((`,
/// or subscript reparses the text around it.
const MAX_WORD_BYTES: usize = 2 * MAX_SHELL_BYTES;
/// Arithmetic texts open around a node, such as nested subscripts.
const MAX_ARITHMETIC_DEPTH: usize = 4;
/// Tokens in one parse.
const MAX_TOKENS: usize = 2048;
// `brush-parser` and the walker recurse once per nesting level. A debug build
// overflows a 2 MiB thread stack (tokio's worker default) near 100 nested
// groups or `${`, and near 450 `!` in `[[ ]]`; these bounds keep the sum of
// all of them well inside it.
/// Open groups, compound commands, and parentheses in the token stream.
const MAX_SHELL_NESTING: usize = 32;
/// `!`, `&&`, and `||` in one `[[ ]]`.
const MAX_TEST_OPS: usize = 32;
/// `${...}` in one word that hold more than a name, an operator, and plain text.
const MAX_WORD_EXPANSIONS: usize = 24;
/// Parentheses and brackets in one word that has an arithmetic context.
const MAX_WORD_BRACKETS: usize = 256;
/// Levels of the walk, across substitutions.
const MAX_WALK_DEPTH: usize = 64;
/// `brush-parser` backtracks exponentially on nested `case` (reubeno/brush#1420).
const MAX_CASE_NESTING: usize = 4;
const MAX_CASE_COUNT: usize = 8;

pub(super) struct Analysis {
    pub(super) units: Vec<String>,
    pub(super) inner: Vec<String>,
    pub(super) files: Vec<FileWord>,
    pub(super) literal: bool,
    pub(super) unanalyzable: bool,
}

/// An argument or redirection target that is literal text, so that it may name a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FileWord {
    pub(super) text: String,
    /// The shell itself writes it (`> file`).
    pub(super) written: bool,
}

struct Unanalyzable;
type Scan<T = ()> = Result<T, Unanalyzable>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Quoting {
    Unquoted,
    Double,
    HereDoc,
    /// The word of `${x:-word}` inside double quotes (`true`) or a
    /// here-document.
    Word(bool),
}

#[derive(Default)]
struct Walker {
    commands: Vec<(bool, String)>,
    files: Vec<FileWord>,
    nodes: usize,
    /// Open process substitutions around the current node.
    processes: usize,
    /// Open arithmetic texts around the current node.
    arithmetic: usize,
    /// Recursion depth of the walk.
    levels: usize,
    parses: usize,
    parsed_bytes: usize,
    word_bytes: usize,
}

pub(super) fn analyze(src: &str) -> Analysis {
    let mut walker = Walker::default();
    let literal = walker.top(src);
    let Ok(literal) = literal else {
        return Analysis {
            units: Vec::new(),
            inner: Vec::new(),
            files: Vec::new(),
            literal: false,
            unanalyzable: true,
        };
    };
    let (mut units, mut inner) = (literal.clone().unwrap_or_default(), Vec::new());
    for (top, cmd) in walker.commands {
        if units.contains(&cmd) || inner.contains(&cmd) {
            continue;
        }
        if top && literal.is_none() {
            units.push(cmd);
        } else {
            inner.push(cmd);
        }
    }
    Analysis {
        units,
        inner,
        files: walker.files,
        literal: literal.is_some(),
        unanalyzable: false,
    }
}

/// Extglob off, as `bash -c` starts; `shopt` is outside the subset.
fn options() -> ParserOptions {
    ParserOptions {
        enable_extended_globbing: false,
        ..ParserOptions::default()
    }
}

/// Checks text before a word parser reads it. `brush-parser` recurses for each
/// `${` that holds more than a name, an operator, and plain text, and for each
/// parenthesis or bracket in arithmetic, which only such a `${`, `$((`, or a
/// subscript assignment opens. Counting them all, quoted or not, never
/// undercounts.
fn check_word(text: &str) -> Scan {
    let mut expansions = 0;
    let mut arithmetic = text.contains("$((") || subscript_assignment(text);
    for (i, _) in text.match_indices("${") {
        if !flat_expansion(text.get(i + 2..).unwrap_or_default()) {
            expansions += 1;
            arithmetic = true;
        }
    }
    let brackets = || text.bytes().filter(|b| matches!(b, b'(' | b'[')).count();
    if expansions > MAX_WORD_EXPANSIONS || (arithmetic && brackets() > MAX_WORD_BRACKETS) {
        return Err(Unanalyzable);
    }
    Ok(())
}

/// Whether the text after a `${` reaches its `}` with only a name, operators,
/// plain text, and one simple subscript.
fn flat_expansion(rest: &str) -> bool {
    let Some((body, _)) = rest.split_once('}') else {
        return false;
    };
    body.matches('[').count() <= 1
        && body.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'#'
                        | b'@'
                        | b'*'
                        | b'!'
                        | b'?'
                        | b':'
                        | b'='
                        | b'+'
                        | b'%'
                        | b'/'
                        | b'^'
                        | b','
                        | b'.'
                        | b'-'
                        | b'~'
                        | b' '
                        | b'['
                        | b']'
                )
        })
}

/// `name[` at the start, which `brush-parser` reads as an array element
/// assignment with an arithmetic subscript.
fn subscript_assignment(text: &str) -> bool {
    let name = text
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    name > 0 && !text.as_bytes()[0].is_ascii_digit() && text.as_bytes().get(name) == Some(&b'[')
}

/// The part of a word that Bash may brace-expand: from its first unquoted `{`
/// to its last `}`, when that holds a `,` or `..`.
fn brace_expansion<'a>(value: &'a str, pieces: &[WordPieceWithSource]) -> Option<&'a str> {
    let open = pieces.iter().find_map(|p| match &p.piece {
        WordPiece::Text(t) => t.find('{').map(|i| p.start_index + i),
        _ => None,
    })?;
    let braces = value.get(open..=value.rfind('}')?)?;
    (braces.contains(',') || braces.contains("..")).then_some(braces)
}

/// Where a `case` pattern may start or continue.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pattern {
    None,
    /// After `in` or `;;` and any newlines.
    Start,
    /// In a pattern; whether it opened with `(`.
    Words(bool),
}

/// Token checks before parsing: the parser limits, and token sequences where
/// Bash reads a different command than `brush-parser`.
fn check_tokens(src: &str, tokens: &[Token]) -> Scan {
    if tokens.len() > MAX_TOKENS {
        return Err(Unanalyzable);
    }
    // Bash reads no comment inside `[[ ]]` or right after a parenthesis that
    // may close a compound assignment, an extglob group, or arithmetic.
    let risky_comment = |from: usize, to: usize, tests: usize| {
        src.get(from..to)
            .and_then(|text| text.find('#'))
            .is_some_and(|hash| {
                tests > 0
                    || matches!(
                        src.as_bytes().get((from + hash).wrapping_sub(1)),
                        Some(b'(' | b')')
                    )
            })
    };
    // An upper bound on how deeply the parser recurses: every opening word or
    // parenthesis counts, a closing one only where the parser cannot read it
    // as a plain word (an argument such as `: fi` closes nothing).
    let (mut depth, mut max_depth, mut parens) = (0usize, 0, 0usize);
    let (mut cases, mut max_cases, mut total_cases) = (0usize, 0, 0);
    let (mut tests, mut test_parens, mut test_ops, mut end) = (0usize, 0usize, 0, 0);
    // The parenthesis level outside an open compound assignment `name=(...)`
    // or arithmetic command `((...))`, where any token is text.
    let (mut array, mut arith) = (None, None);
    let mut pattern = Pattern::None;
    // After `;`, `&`, a newline, or a closing word.
    let mut command_start = true;
    for (i, t) in tokens.iter().enumerate() {
        let (start, stop) = (t.location().start.byte_offset, t.location().end.byte_offset);
        // Comments fill the gaps between tokens; `brush-parser` also folds a
        // comment into the newline operator that ends it.
        if risky_comment(end, start, tests)
            || (matches!(t, Token::Operator(o, _) if o == "\n")
                && risky_comment(start, stop, tests))
        {
            return Err(Unanalyzable);
        }
        end = end.max(stop);
        let next = tokens.get(i + 1);
        let next_op =
            |ops: &[&str]| matches!(next, Some(Token::Operator(o, _)) if ops.contains(&o.as_str()));
        let mut closed = false;
        let w = match t {
            Token::Operator(o, _) => {
                match o.as_str() {
                    "(" => {
                        if array.is_none()
                            && matches!(tokens.get(i.wrapping_sub(1)),
                                Some(Token::Word(name, l)) if name.ends_with('=') && l.end.byte_offset == start)
                        {
                            array = Some(parens);
                        }
                        if arith.is_none()
                            && matches!(next, Some(Token::Operator(n, l)) if n == "(" && l.start.byte_offset == stop)
                        {
                            arith = Some(parens);
                        }
                        test_parens += usize::from(tests > 0);
                        parens += 1;
                        depth += 1;
                    }
                    // A pattern without `(` ends at a `)` that closes nothing.
                    ")" if pattern != Pattern::Words(false) && parens > 0 => {
                        parens -= 1;
                        depth = depth.saturating_sub(1);
                        test_parens = test_parens.saturating_sub(1);
                        if array == Some(parens) {
                            array = None;
                        }
                        if arith == Some(parens) {
                            arith = None;
                        }
                    }
                    "&&" | "||" if tests > 0 => test_ops += 1,
                    // Bash reads `<<` inside `[[ ]]` as part of a word.
                    "<<" | "<<-" | "<<<" if tests > 0 => return Err(Unanalyzable),
                    // Bash decodes `$'...'` and `$"..."` in a here-document
                    // delimiter; `brush-parser` keeps the `$`.
                    "<<" | "<<-"
                        if matches!(next, Some(Token::Word(_, l))
                            if src.get(l.start.byte_offset..l.end.byte_offset).is_none_or(|raw| raw.contains('$'))) =>
                    {
                        return Err(Unanalyzable);
                    }
                    _ => {}
                }
                pattern = match (pattern, o.as_str()) {
                    (_, ";;" | ";&" | ";;&") | (Pattern::Start, "\n") => Pattern::Start,
                    (Pattern::Start, "(") => Pattern::Words(true),
                    (Pattern::Words(p), "|") => Pattern::Words(p),
                    _ => Pattern::None,
                };
                command_start = matches!(o.as_str(), ";" | "&" | "\n");
                max_depth = max_depth.max(depth);
                continue;
            }
            Token::Word(w, _) => w.as_str(),
        };
        // The parser reads the subscript of an assignment as arithmetic.
        if subscript_assignment(w) {
            check_word(w)?;
        }
        // A comment that `brush-parser` dropped from inside a word, as in
        // `$((1 #...))`, where Bash reads no comment.
        if src
            .get(start..stop)
            .is_some_and(|raw| raw.matches('#').count() != w.matches('#').count())
        {
            return Err(Unanalyzable);
        }
        // Bash reads `a[ #]` or `([ #]=1)` as one word up to the closing `]`.
        let subscript = w.split_once('[').is_some_and(|(name, _)| {
            (name.is_empty() && array.is_some())
                || (!name.is_empty()
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    && !name.as_bytes()[0].is_ascii_digit())
        });
        if subscript && w.matches('[').count() > w.matches(']').count() {
            return Err(Unanalyzable);
        }
        // `brush-parser` reads only digits before a redirection, Bash also a
        // named descriptor `{name}>f`, whose subscript it expands.
        if w.starts_with('{')
            && w.ends_with('}')
            && matches!(next, Some(Token::Operator(o, l))
                if l.start.byte_offset == stop && (o.starts_with(['<', '>']) || o.starts_with("&>")))
        {
            return Err(Unanalyzable);
        }
        let plain = tests == 0 && array.is_none() && arith.is_none();
        match w {
            "case"
                if matches!(next, Some(Token::Word(..)))
                    && tokens
                        .get(i + 2..)
                        .unwrap_or_default()
                        .iter()
                        .find(|t| !matches!(t, Token::Operator(o, _) if o == "\n"))
                        .is_some_and(|t| matches!(t, Token::Word(s, _) if s == "in")) =>
            {
                cases += 1;
                total_cases += 1;
                max_cases = max_cases.max(cases);
                depth += 1;
            }
            "esac"
                if plain
                    && !next_op(&[")", "|"])
                    && match pattern {
                        Pattern::None => command_start,
                        Pattern::Start => true,
                        Pattern::Words(_) => false,
                    } =>
            {
                cases = cases.saturating_sub(1);
                depth = depth.saturating_sub(1);
                closed = true;
            }
            "}" | "fi" | "done" if plain && command_start && pattern == Pattern::None => {
                depth = depth.saturating_sub(1);
                closed = true;
            }
            "[[" => {
                if tests == 0 {
                    test_ops = 0;
                }
                tests += 1;
                depth += 1;
            }
            // Inside a parenthesized test group Bash does not end the test at `]]`.
            "]]" if test_parens > 0 => return Err(Unanalyzable),
            // `]]` after an operator is an operand.
            "]]" if tests > 0
                && match tokens.get(i.wrapping_sub(1)) {
                    Some(Token::Word(p, _)) => !matches!(
                        p.as_str(),
                        "[[" | "!"
                            | "=="
                            | "="
                            | "!="
                            | "=~"
                            | "-eq"
                            | "-ne"
                            | "-lt"
                            | "-le"
                            | "-gt"
                            | "-ge"
                            | "-ef"
                            | "-nt"
                            | "-ot"
                    ),
                    Some(Token::Operator(o, _)) => o == ")",
                    None => false,
                } =>
            {
                tests -= 1;
                depth = depth.saturating_sub(1);
            }
            "!" if tests > 0 => test_ops += 1,
            "{" | "if" | "while" | "until" | "for" | "select" | "coproc" => depth += 1,
            _ => {}
        }
        if test_ops > MAX_TEST_OPS {
            return Err(Unanalyzable);
        }
        pattern = match (pattern, w) {
            (_, "in") => Pattern::Start,
            (Pattern::Start, "esac") | (Pattern::None, _) => Pattern::None,
            (Pattern::Start, _) => Pattern::Words(false),
            (Pattern::Words(p), _) => Pattern::Words(p),
        };
        command_start = closed;
        max_depth = max_depth.max(depth);
    }
    if risky_comment(end, src.len(), tests)
        || max_depth > MAX_SHELL_NESTING
        || max_cases > MAX_CASE_NESTING
        || total_cases > MAX_CASE_COUNT
    {
        return Err(Unanalyzable);
    }
    Ok(())
}

/// The literal track: the source text of each simple command when the whole
/// program is plain literal commands, otherwise `None`.
fn literal_units(src: &str, tokens: &[Token], program: &ast::Program) -> Option<Vec<String>> {
    // Text outside every token is a comment or a line continuation unless blank.
    let mut at = 0;
    for t in tokens {
        let loc = t.location();
        let gap = src.get(at..loc.start.byte_offset)?;
        if !gap.bytes().all(|b| matches!(b, b' ' | b'\t' | b'\n')) {
            return None;
        }
        // `brush-parser` folds a comment into the newline operator after it.
        if let Token::Operator(op, _) = t
            && (!matches!(op.as_str(), "&&" | "||" | ";" | "|" | "\n")
                || src.get(loc.start.byte_offset..loc.end.byte_offset) != Some(op.as_str()))
        {
            return None;
        }
        at = at.max(loc.end.byte_offset);
    }
    if !src
        .get(at..)?
        .bytes()
        .all(|b| matches!(b, b' ' | b'\t' | b'\n'))
    {
        return None;
    }
    let mut units = Vec::new();
    for item in program.complete_commands.iter().flat_map(|c| &c.0) {
        if !matches!(item.1, ast::SeparatorOperator::Sequence) {
            return None;
        }
        for pipeline in
            std::iter::once(&item.0.first).chain(item.0.additional.iter().map(|a| match a {
                ast::AndOr::And(p) | ast::AndOr::Or(p) => p,
            }))
        {
            if pipeline.timed.is_some() || pipeline.bang {
                return None;
            }
            for cmd in &pipeline.seq {
                let ast::Command::Simple(simple) = cmd else {
                    return None;
                };
                units.push(literal_simple(src, simple)?);
            }
        }
    }
    (!units.is_empty()).then_some(units)
}

fn literal_simple(src: &str, simple: &ast::SimpleCommand) -> Option<String> {
    if simple.prefix.is_some() {
        return None;
    }
    let first = simple.word_or_name.as_ref()?;
    // An interactive shell (`job` input) reads `^old^new` as a history substitution.
    if first.value.starts_with('^') {
        return None;
    }
    let mut words = vec![first];
    for item in simple.suffix.iter().flat_map(|s| &s.0) {
        let ast::CommandPrefixOrSuffixItem::Word(w) = item else {
            return None;
        };
        words.push(w);
    }
    for w in &words {
        let loc = w.loc.as_ref()?;
        // A differing source span means the tokenizer removed a line continuation.
        if src.get(loc.start.byte_offset..loc.end.byte_offset)? != w.value
            || !literal_word(&w.value)
            // A trailing `!` starts no history expansion only before a blank.
            || (w.value.ends_with('!')
                && !matches!(
                    src.as_bytes().get(loc.end.byte_offset),
                    None | Some(b' ' | b'\t' | b'\n')
                ))
        {
            return None;
        }
    }
    let (start, end) = (first.loc.as_ref()?, words.last()?.loc.as_ref()?);
    src.get(start.start.byte_offset..end.end.byte_offset)
        .map(str::to_owned)
}

/// Whether a word is literal text for `bash -c` and for an interactive shell
/// reading `job` input, where readline edits the line with control characters
/// and `!` starts a history expansion.
fn literal_word(value: &str) -> bool {
    const META: &[char] = &[
        '*', '?', '[', ']', '\\', '#', '$', '`', '<', '>', '(', ')', '|', '&', ';', '\'', '"',
    ];
    let Ok(pieces) = word::parse(value, &options()) else {
        return false;
    };
    // A line break inside quotes only continues the line.
    let control = |t: &str| t.chars().any(|c| c.is_control() && c != '\n');
    // `~` expands at the start and after `=` or `:`, a `{` at the start or with
    // `,` or `..` may be a group or a brace expansion, and `!` expands history
    // unless it ends the word.
    let text = |at: usize, t: &str| {
        t.char_indices().all(|(i, c)| match c {
            '~' => at + i > 0 && !matches!(value.as_bytes()[at + i - 1], b'=' | b':'),
            '{' | '}' => {
                at + i > 0 && value != "}" && !value.contains(',') && !value.contains("..")
            }
            '!' => at + i > 0 && at + i + 1 == value.len(),
            _ => !META.contains(&c) && !c.is_control(),
        })
    };
    pieces.iter().all(|p| match &p.piece {
        WordPiece::Text(t) => text(p.start_index, t),
        // History expansion may not know that a later line is still quoted.
        WordPiece::SingleQuotedText(t) => !control(t) && !(t.contains('\n') && t.contains('!')),
        WordPiece::DoubleQuotedSequence(inner) => {
            value
                .get(p.start_index..p.end_index)
                .is_some_and(|raw| !raw.contains(['\\', '$', '`', '!']))
                && inner
                    .iter()
                    .all(|i| matches!(&i.piece, WordPiece::Text(t) if !control(t)))
        }
        WordPiece::AnsiCQuotedText(_)
        | WordPiece::GettextDoubleQuotedSequence(_)
        | WordPiece::TildeExpansion(_)
        | WordPiece::ParameterExpansion(_)
        | WordPiece::CommandSubstitution(_)
        | WordPiece::BackquotedCommandSubstitution(_)
        | WordPiece::EscapeSequence(_)
        | WordPiece::ArithmeticExpression(_) => false,
    })
}

impl Walker {
    fn tick(&mut self) -> Scan {
        self.nodes += 1;
        if self.nodes > MAX_SHELL_NODES {
            return Err(Unanalyzable);
        }
        Ok(())
    }

    /// Runs one recursive step of the walk. An error ends the whole analysis,
    /// so the level is restored only on success.
    fn nested(&mut self, step: impl FnOnce(&mut Self) -> Scan) -> Scan {
        self.levels += 1;
        if self.levels > MAX_WALK_DEPTH {
            return Err(Unanalyzable);
        }
        step(self)?;
        self.levels -= 1;
        Ok(())
    }

    fn parse(&mut self, src: &str, depth: usize) -> Scan<(Vec<Token>, ast::Program)> {
        self.parses += 1;
        self.parsed_bytes += src.len();
        if depth > MAX_SHELL_DEPTH
            || self.parses > MAX_PARSES
            || self.parsed_bytes > MAX_PARSED_BYTES
        {
            return Err(Unanalyzable);
        }
        let opts = options();
        let tokens =
            uncached_tokenize_str(src, &opts.tokenizer_options()).map_err(|_| Unanalyzable)?;
        check_tokens(src, &tokens)?;
        let program = parse_tokens(&tokens, &opts).map_err(|_| Unanalyzable)?;
        Ok((tokens, program))
    }

    /// Charges `text` against the word parse budget before a word parser reads it.
    fn charge_word(&mut self, text: &str) -> Scan {
        self.word_bytes += text.len();
        if self.word_bytes > MAX_WORD_BYTES {
            return Err(Unanalyzable);
        }
        Ok(())
    }

    /// Walks the top-level script and returns the literal units.
    fn top(&mut self, src: &str) -> Scan<Option<Vec<String>>> {
        // Control bytes other than blanks and line ends edit the line when
        // `job` input reaches an interactive shell.
        if src.len() > MAX_SHELL_BYTES
            || src
                .bytes()
                .any(|b| matches!(b, 0..=8 | 0x0b | 0x0c | 0x0e..=0x1f | 0x7f))
        {
            return Err(Unanalyzable);
        }
        let (tokens, program) = self.parse(src, 0)?;
        self.program(&program, true, 0)?;
        Ok(literal_units(src, &tokens, &program))
    }

    fn script(&mut self, src: &str, depth: usize) -> Scan {
        let (_, program) = self.parse(src, depth)?;
        self.program(&program, false, depth)
    }

    fn program(&mut self, program: &ast::Program, top: bool, depth: usize) -> Scan {
        for list in &program.complete_commands {
            self.list(list, top, depth)?;
        }
        Ok(())
    }

    fn list(&mut self, list: &ast::CompoundList, top: bool, depth: usize) -> Scan {
        for item in &list.0 {
            self.pipeline(&item.0.first, top, depth)?;
            for next in &item.0.additional {
                let (ast::AndOr::And(p) | ast::AndOr::Or(p)) = next;
                self.pipeline(p, top, depth)?;
            }
        }
        Ok(())
    }

    fn pipeline(&mut self, pipeline: &ast::Pipeline, top: bool, depth: usize) -> Scan {
        for cmd in &pipeline.seq {
            self.command(cmd, top, pipeline.timed.is_some(), depth)?;
        }
        Ok(())
    }

    fn command(&mut self, cmd: &ast::Command, top: bool, timed: bool, depth: usize) -> Scan {
        self.tick()?;
        self.nested(|w| match cmd {
            ast::Command::Simple(simple) => w.simple(simple, top, timed, depth),
            ast::Command::Compound(compound, redirects) => {
                w.compound(compound, depth)?;
                w.redirects(redirects.as_ref(), depth)
            }
            ast::Command::Function(f) => {
                w.word(&f.fname.value, depth)?;
                w.compound(&f.body.0, depth)?;
                w.redirects(f.body.1.as_ref(), depth)
            }
        })
    }

    fn compound(&mut self, compound: &ast::CompoundCommand, depth: usize) -> Scan {
        use ast::CompoundCommand as C;
        match compound {
            C::Arithmetic(a) => self.arithmetic(&a.expr.value, depth),
            C::ArithmeticForClause(f) => {
                for e in [&f.initializer, &f.condition, &f.updater]
                    .into_iter()
                    .flatten()
                {
                    self.arithmetic(&e.value, depth)?;
                }
                self.list(&f.body.list, false, depth)
            }
            C::BraceGroup(b) => self.list(&b.list, false, depth),
            C::Subshell(s) => self.list(&s.list, false, depth),
            C::ForClause(f) => {
                for w in f.values.iter().flatten() {
                    self.word(&w.value, depth)?;
                }
                self.list(&f.body.list, false, depth)
            }
            C::CaseClause(c) => {
                self.word(&c.value.value, depth)?;
                for item in &c.cases {
                    for p in &item.patterns {
                        self.word(&p.value, depth)?;
                    }
                    if let Some(cmd) = &item.cmd {
                        self.list(cmd, false, depth)?;
                    }
                }
                Ok(())
            }
            C::IfClause(i) => {
                self.list(&i.condition, false, depth)?;
                self.list(&i.then, false, depth)?;
                for e in i.elses.iter().flatten() {
                    if let Some(c) = &e.condition {
                        self.list(c, false, depth)?;
                    }
                    self.list(&e.body, false, depth)?;
                }
                Ok(())
            }
            C::WhileClause(w) | C::UntilClause(w) => {
                self.list(&w.0, false, depth)?;
                self.list(&w.1.list, false, depth)
            }
            // Outside the subset.
            C::Coprocess(_) => Err(Unanalyzable),
            C::ExtendedTest(t) => self.test(&t.expr, depth),
        }
    }

    fn test(&mut self, expr: &ast::ExtendedTestExpr, depth: usize) -> Scan {
        use ast::ExtendedTestExpr as T;
        self.nested(|w| match expr {
            T::And(a, b) | T::Or(a, b) => {
                w.test(a, depth)?;
                w.test(b, depth)
            }
            T::Not(e) | T::Parenthesized(e) => w.test(e, depth),
            T::UnaryTest(_, x) => w.word(&x.value, depth).map(drop),
            T::BinaryTest(op, a, b) => {
                // Bash counts parentheses of a regex across expansions and
                // `]]`, so an unbalanced regex ends elsewhere.
                if matches!(op, ast::BinaryPredicate::StringMatchesRegex)
                    && b.value.matches('(').count() != b.value.matches(')').count()
                {
                    return Err(Unanalyzable);
                }
                w.word(&a.value, depth)?;
                w.word(&b.value, depth).map(drop)
            }
        })
    }

    fn redirects(&mut self, list: Option<&ast::RedirectList>, depth: usize) -> Scan {
        for r in list.iter().flat_map(|l| &l.0) {
            self.redirect(r, depth)?;
        }
        Ok(())
    }

    fn redirect(&mut self, r: &ast::IoRedirect, depth: usize) -> Scan {
        use ast::IoFileRedirectTarget as T;
        match r {
            ast::IoRedirect::File(_, kind, target) => match target {
                T::Duplicate(w) => {
                    // Bash 5.2 expands a target that is no descriptor a second
                    // time, so even quoted `$(...)` runs (`>&'$(cmd)'`).
                    let v = w.value.as_str();
                    let fd = v.strip_suffix('-').unwrap_or(v);
                    if !fd.bytes().all(|b| b.is_ascii_digit())
                        && (v.contains(['$', '`']) || v.contains("<(") || v.contains(">("))
                    {
                        return Err(Unanalyzable);
                    }
                    self.word(v, depth).map(drop)
                }
                T::Filename(w) => {
                    let pieces = self.word(&w.value, depth)?;
                    self.file(&pieces, !matches!(kind, ast::IoFileRedirectKind::Read));
                    Ok(())
                }
                T::Fd(_) => Ok(()),
                T::ProcessSubstitution(_, s) => self.process(s, depth),
            },
            ast::IoRedirect::HereDocument(_, doc) => self.heredoc(doc, depth),
            ast::IoRedirect::HereString(_, w) => self.word(&w.value, depth).map(drop),
            ast::IoRedirect::OutputAndError(w, _) => {
                let pieces = self.word(&w.value, depth)?;
                self.file(&pieces, true);
                Ok(())
            }
        }
    }

    fn process(&mut self, s: &ast::SubshellCommand, depth: usize) -> Scan {
        self.processes += 1;
        let r = self.list(&s.list, false, depth);
        self.processes -= 1;
        r
    }

    fn heredoc(&mut self, doc: &ast::IoHereDocument, depth: usize) -> Scan {
        // Inside arithmetic, the body Bash reads can turn `$((` into a command
        // substitution.
        if self.arithmetic > 0 {
            return Err(Unanalyzable);
        }
        // Inside a substitution Bash also ends the body at a line that starts
        // with the delimiter and has a `)` after it.
        self.charge_word(&doc.here_end.value)?;
        let tag = word::parse(&doc.here_end.value, &options())
            .ok()
            .and_then(|pieces| unquoted(&pieces))
            .unwrap_or_else(|| doc.here_end.value.clone());
        let nested = depth > 0 || self.processes > 0;
        for line in doc.doc.value.lines().filter(|_| nested) {
            let line = if doc.remove_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if line
                .strip_prefix(tag.as_str())
                .is_some_and(|rest| rest.contains(')'))
            {
                return Err(Unanalyzable);
            }
        }
        if !doc.requires_expansion {
            return Ok(());
        }
        check_word(&doc.doc.value)?;
        self.charge_word(&doc.doc.value)?;
        let pieces = word::parse_heredoc(&doc.doc.value, &options()).map_err(|_| Unanalyzable)?;
        self.pieces(&doc.doc.value, &pieces, Quoting::HereDoc, depth)
    }

    fn simple(
        &mut self,
        simple: &ast::SimpleCommand,
        top: bool,
        timed: bool,
        depth: usize,
    ) -> Scan {
        use ast::CommandPrefixOrSuffixItem as I;
        let mut argv = Vec::new();
        let prefix = simple.prefix.iter().flat_map(|p| &p.0);
        let suffix = simple.suffix.iter().flat_map(|s| &s.0);
        let name = simple.word_or_name.clone().map(I::Word);
        for item in prefix
            .map(Some)
            .chain([name.as_ref()])
            .chain(suffix.map(Some))
            .flatten()
        {
            self.tick()?;
            match item {
                I::IoRedirect(r) => self.redirect(r, depth)?,
                I::Word(w) => argv.push((w.value.as_str(), Some(self.word(&w.value, depth)?))),
                I::AssignmentWord(a, w) => {
                    self.assignment(a, depth)?;
                    // An assignment after the command name is an argument, as in `declare a=1`.
                    if !argv.is_empty() {
                        self.charge_word(&w.value)?;
                        argv.push((w.value.as_str(), word::parse(&w.value, &options()).ok()));
                    }
                }
                I::ProcessSubstitution(_, s) => self.process(s, depth)?,
            }
        }
        if argv.is_empty() {
            return Ok(());
        }
        let raw: Vec<&str> = argv.iter().map(|(w, _)| *w).collect();
        self.record(top, raw.join(" "));
        let plain: Vec<String> = argv
            .iter()
            .map(|(w, pieces)| {
                pieces
                    .as_deref()
                    .and_then(unquoted)
                    .unwrap_or_else(|| (*w).to_owned())
            })
            .collect();
        self.record(false, plain.join(" "));
        for (_, pieces) in &argv[1..] {
            if let Some(pieces) = pieces {
                self.file(pieces, false);
            }
        }
        // `shopt` is outside the subset. Bash accepts `time` where
        // `brush-parser` reads a command name (`! time cmd`, `time time cmd`,
        // `>f time cmd`) and options other than `-p` after it (`time -- cmd`);
        // and it brace-expands the name before it looks the command up.
        if plain[0] == "shopt"
            || plain[0] == "time"
            || (timed && plain[0].starts_with('-'))
            || argv[0]
                .1
                .as_deref()
                .is_some_and(|pieces| brace_expansion(argv[0].0, pieces).is_some())
        {
            return Err(Unanalyzable);
        }
        Ok(())
    }

    /// Notes a word that may name a file. One built at run time (`$dir/x`, `*.pem`) is unknown.
    fn file(&mut self, pieces: &[WordPieceWithSource], written: bool) {
        let home = matches!(
            pieces.first().map(|p| &p.piece),
            Some(WordPiece::TildeExpansion(word::TildeExpr::Home))
        );
        let Some(text) = unquoted(&pieces[usize::from(home)..]) else {
            return;
        };
        let text = if home { format!("~{text}") } else { text };
        let word = FileWord { text, written };
        if !word.text.is_empty() && !self.files.contains(&word) {
            self.files.push(word);
        }
    }

    fn record(&mut self, top: bool, cmd: String) {
        if !self.commands.iter().any(|(_, c)| *c == cmd) {
            self.commands.push((top, cmd));
        }
    }

    fn assignment(&mut self, a: &ast::Assignment, depth: usize) -> Scan {
        match &a.name {
            ast::AssignmentName::VariableName(_) => {}
            ast::AssignmentName::ArrayElementName(_, index) => self.arithmetic(index, depth)?,
        }
        match &a.value {
            ast::AssignmentValue::Scalar(w) => self.word(&w.value, depth).map(drop),
            ast::AssignmentValue::Array(items) => {
                for (key, value) in items {
                    if let Some(key) = key {
                        self.arithmetic(&key.value, depth)?;
                    }
                    self.word(&value.value, depth)?;
                }
                Ok(())
            }
        }
    }

    /// Walks a word and returns its pieces.
    fn word(&mut self, text: &str, depth: usize) -> Scan<Vec<WordPieceWithSource>> {
        check_word(text)?;
        self.charge_word(text)?;
        let pieces = word::parse(text, &options()).map_err(|_| Unanalyzable)?;
        // Bash brace-expands before any other expansion, so the parts of a
        // brace expression can assemble `$[`, `$(`, `<(`, or quotes.
        if brace_expansion(text, &pieces).is_some_and(|braces| {
            braces.contains(['$', '`', '<', '>', '(', ')', '[', ']', '\'', '"', '\\'])
        }) {
            return Err(Unanalyzable);
        }
        self.pieces(text, &pieces, Quoting::Unquoted, depth)?;
        Ok(pieces)
    }

    /// Arithmetic text, an array subscript, or a substring offset: Bash expands
    /// it like double-quoted text before evaluating it.
    fn arithmetic(&mut self, text: &str, depth: usize) -> Scan {
        // Bash may read `$((` as a command substitution instead: when the text
        // has a comment (`$(( #))`, a `#` that is no base as in `16#ff`), a
        // line break, or unbalanced parentheses (`$((cmd) ))`).
        let comment = text
            .char_indices()
            .any(|(i, c)| c == '#' && text[..i].chars().last().is_none_or(char::is_whitespace));
        let mut open = 0usize;
        let balanced = text.chars().all(|c| match c {
            '(' => {
                open += 1;
                true
            }
            ')' => open.checked_sub(1).map(|o| open = o).is_some(),
            _ => true,
        }) && open == 0;
        if depth >= MAX_SHELL_DEPTH
            || self.arithmetic >= MAX_ARITHMETIC_DEPTH
            || comment
            || text.contains('\n')
            || !balanced
        {
            return Err(Unanalyzable);
        }
        check_word(text)?;
        self.charge_word(text)?;
        let pieces = word::parse_heredoc(text, &options()).map_err(|_| Unanalyzable)?;
        self.arithmetic += 1;
        self.pieces(text, &pieces, Quoting::HereDoc, depth + 1)?;
        self.arithmetic -= 1;
        Ok(())
    }

    fn pieces(
        &mut self,
        src: &str,
        pieces: &[WordPieceWithSource],
        quoting: Quoting,
        depth: usize,
    ) -> Scan {
        self.nested(|w| {
            for p in pieces {
                w.tick()?;
                w.piece(src, p, quoting, depth)?;
            }
            Ok(())
        })
    }

    fn piece(
        &mut self,
        src: &str,
        p: &WordPieceWithSource,
        quoting: Quoting,
        depth: usize,
    ) -> Scan {
        match &p.piece {
            WordPiece::Text(t) => {
                // `${` with no closing brace parses as text (reubeno/brush#540).
                if t == "$" && src.get(p.end_index..).is_some_and(|r| r.starts_with('{')) {
                    return Err(Unanalyzable);
                }
                if quoting == Quoting::Unquoted && (t.contains("<(") || t.contains(">(")) {
                    return Err(Unanalyzable);
                }
                Ok(())
            }
            WordPiece::SingleQuotedText(_)
            | WordPiece::AnsiCQuotedText(_)
            | WordPiece::EscapeSequence(_)
            | WordPiece::TildeExpansion(_) => Ok(()),
            WordPiece::DoubleQuotedSequence(inner)
            | WordPiece::GettextDoubleQuotedSequence(inner) => {
                self.pieces(src, inner, Quoting::Double, depth)
            }
            WordPiece::ParameterExpansion(expr) => self.parameter(expr, quoting, depth),
            WordPiece::CommandSubstitution(body) => self.script(body, depth + 1),
            // Unquoted, `brush-parser` removes the backslash before `$`, `` ` ``,
            // and `\`, as Bash does.
            WordPiece::BackquotedCommandSubstitution(body) if quoting == Quoting::Unquoted => {
                self.script(body, depth + 1)
            }
            WordPiece::BackquotedCommandSubstitution(_) => {
                let raw = src
                    .get(p.start_index + 1..p.end_index.saturating_sub(1))
                    .ok_or(Unanalyzable)?;
                self.script(&backquoted(raw, quoting == Quoting::Double), depth + 1)
            }
            // The legacy `$[...]` is outside the subset.
            WordPiece::ArithmeticExpression(_)
                if src
                    .get(p.start_index..)
                    .is_some_and(|r| r.starts_with("$[")) =>
            {
                Err(Unanalyzable)
            }
            WordPiece::ArithmeticExpression(e) => self.arithmetic(&e.value, depth),
        }
    }

    fn parameter(&mut self, expr: &ParameterExpr, quoting: Quoting, depth: usize) -> Scan {
        use ParameterExpr as E;
        let (parameter, words): (&Parameter, [Option<&String>; 2]) = match expr {
            E::Parameter { parameter, .. }
            | E::ParameterLength { parameter, .. }
            | E::Transform { parameter, .. } => (parameter, [None, None]),
            E::UseDefaultValues {
                parameter,
                default_value: w,
                ..
            }
            | E::AssignDefaultValues {
                parameter,
                default_value: w,
                ..
            }
            | E::IndicateErrorIfNullOrUnset {
                parameter,
                error_message: w,
                ..
            }
            | E::UseAlternativeValue {
                parameter,
                alternative_value: w,
                ..
            }
            | E::RemoveSmallestSuffixPattern {
                parameter,
                pattern: w,
                ..
            }
            | E::RemoveLargestSuffixPattern {
                parameter,
                pattern: w,
                ..
            }
            | E::RemoveSmallestPrefixPattern {
                parameter,
                pattern: w,
                ..
            }
            | E::RemoveLargestPrefixPattern {
                parameter,
                pattern: w,
                ..
            }
            | E::UppercaseFirstChar {
                parameter,
                pattern: w,
                ..
            }
            | E::UppercasePattern {
                parameter,
                pattern: w,
                ..
            }
            | E::LowercaseFirstChar {
                parameter,
                pattern: w,
                ..
            }
            | E::LowercasePattern {
                parameter,
                pattern: w,
                ..
            } => (parameter, [w.as_ref(), None]),
            E::ReplaceSubstring {
                parameter,
                pattern,
                replacement,
                ..
            } => (parameter, [Some(pattern), replacement.as_ref()]),
            E::Substring {
                parameter,
                offset,
                length,
                ..
            } => {
                self.arithmetic(&offset.value, depth)?;
                if let Some(length) = length {
                    self.arithmetic(&length.value, depth)?;
                }
                (parameter, [None, None])
            }
            E::VariableNames { .. } | E::MemberKeys { .. } => return Ok(()),
        };
        match parameter {
            Parameter::NamedWithIndex { index, .. } => self.arithmetic(index, depth)?,
            Parameter::Positional(_)
            | Parameter::Special(_)
            | Parameter::Named(_)
            | Parameter::NamedWithAllIndices { .. } => {}
        }
        for w in words.into_iter().flatten() {
            self.parameter_word(w, quoting, depth)?;
        }
        Ok(())
    }

    /// The word of `${x:-word}` and its like, read as Bash reads it where the
    /// expansion appears.
    fn parameter_word(&mut self, text: &str, quoting: Quoting, depth: usize) -> Scan {
        if depth >= MAX_SHELL_DEPTH {
            return Err(Unanalyzable);
        }
        check_word(text)?;
        self.charge_word(text)?;
        let opts = options();
        let (pieces, quoting) = match quoting {
            Quoting::Unquoted => (word::parse(text, &opts), quoting),
            Quoting::Double | Quoting::Word(true) => (
                word::parse_double_quoted_text(
                    text,
                    DoubleQuotedTextKind::WordInDoubleQuotes,
                    &opts,
                ),
                Quoting::Word(true),
            ),
            Quoting::HereDoc | Quoting::Word(false) => (
                word::parse_double_quoted_text(
                    text,
                    DoubleQuotedTextKind::WordInHereDocOrPrompt,
                    &opts,
                ),
                Quoting::Word(false),
            ),
        };
        let pieces = pieces.map_err(|_| Unanalyzable)?;
        // Between quotes of its own, a quoted word loses every backslash in a
        // backquote body; that reading is outside the subset.
        if quoting != Quoting::Unquoted && text.contains('`') {
            let mut chars = text.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => {
                        chars.next();
                    }
                    '"' => return Err(Unanalyzable),
                    _ => {}
                }
            }
        }
        // Bash can rescan the decoded text of quotes in these words, so `<(`,
        // `$(`, a backquote, or a Bash 5.3 `${ cmd; }` assembled from quoted
        // parts may still run.
        let mut flat = String::new();
        flatten(&pieces, &mut flat)?;
        flat.retain(|c| c != '\'' && c != '"');
        if [
            "<(", ">(", "$(", "\0(", "`", "${ ", "${\t", "${\n", "${|", "\0{ ", "\0{\t", "\0{\n",
            "\0{|",
        ]
        .iter()
        .any(|s| flat.contains(s))
        {
            return Err(Unanalyzable);
        }
        self.pieces(text, &pieces, quoting, depth + 1)
    }
}

/// Appends the literal text of `pieces`, with a NUL for each expansion.
fn flatten(pieces: &[WordPieceWithSource], out: &mut String) -> Scan {
    for p in pieces {
        match &p.piece {
            WordPiece::Text(t) | WordPiece::SingleQuotedText(t) => out.push_str(t),
            WordPiece::EscapeSequence(e) => out.push_str(e.get(1..).unwrap_or_default()),
            // The decoded text of `$'\ooo'` and its like is unknown here.
            WordPiece::AnsiCQuotedText(t) if t.contains('\\') => return Err(Unanalyzable),
            WordPiece::AnsiCQuotedText(t) => out.push_str(t),
            WordPiece::DoubleQuotedSequence(inner)
            | WordPiece::GettextDoubleQuotedSequence(inner) => flatten(inner, out)?,
            WordPiece::TildeExpansion(_)
            | WordPiece::ParameterExpansion(_)
            | WordPiece::CommandSubstitution(_)
            | WordPiece::BackquotedCommandSubstitution(_)
            | WordPiece::ArithmeticExpression(_) => out.push('\0'),
        }
    }
    Ok(())
}

/// The command in a quoted backquote substitution: Bash removes a backslash
/// only before `$`, `` ` ``, `\\`, a newline, and, directly inside double
/// quotes, `"`.
fn backquoted(raw: &str, double: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('\\', Some('$' | '`' | '\\')) => out.extend(chars.next()),
            ('\\', Some('"')) if double => out.extend(chars.next()),
            ('\\', Some('\n')) => {
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

/// The value of a word that is only literal text and quotes.
fn unquoted(pieces: &[WordPieceWithSource]) -> Option<String> {
    let mut out = String::new();
    for p in pieces {
        match &p.piece {
            WordPiece::Text(t) | WordPiece::SingleQuotedText(t) => out.push_str(t),
            WordPiece::EscapeSequence(e) => out.push_str(e.get(1..)?),
            WordPiece::DoubleQuotedSequence(inner) => {
                for i in inner {
                    match &i.piece {
                        WordPiece::Text(t) => out.push_str(t),
                        WordPiece::EscapeSequence(e) => out.push_str(e.get(1..)?),
                        _ => return None,
                    }
                }
            }
            _ => return None,
        }
    }
    Some(out)
}
