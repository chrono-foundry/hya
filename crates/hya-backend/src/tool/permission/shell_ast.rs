//! Bash command analysis for permission rules on the `brush-parser` syntax tree.
//!
//! Two tracks read the same parse. The literal track decides whether prefix
//! `allow` rules may apply: only plain simple commands joined by `;`, `&&`,
//! `||`, `|`, or newlines whose words are literal text. The extraction track
//! walks the whole tree, including nested substitutions and expanding
//! here-documents, and collects every command it can name for `deny` and `ask`
//! rules. Input that does not parse, exceeds the limits below, or uses syntax
//! where Bash and `brush-parser` are known to read different commands is
//! unanalyzable.

use brush_parser::{
    ParserOptions, Token, ast, parse_tokens, uncached_tokenize_str,
    word::{self, DoubleQuotedTextKind, Parameter, ParameterExpr, WordPiece, WordPieceWithSource},
};

const MAX_SHELL_BYTES: usize = 64 * 1024;
/// Nested parses: substitutions, parameter words, arithmetic.
const MAX_SHELL_DEPTH: usize = 16;
const MAX_SHELL_NODES: usize = 4096;
/// Group, keyword, or bracket nesting; `brush-parser` recurses per level and
/// overflows a 2 MiB thread stack near a thousand levels.
const MAX_SHELL_NESTING: usize = 64;
/// `brush-parser` backtracks exponentially on nested `case` (reubeno/brush#1420).
const MAX_CASE_NESTING: usize = 4;
const MAX_CASE_COUNT: usize = 16;

pub(super) struct Analysis {
    pub(super) units: Vec<String>,
    pub(super) inner: Vec<String>,
    pub(super) literal: bool,
    pub(super) unanalyzable: bool,
}

struct Unanalyzable;
type Scan<T = ()> = Result<T, Unanalyzable>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Quoting {
    Unquoted,
    Double,
    HereDoc,
}

#[derive(Default)]
struct Walker {
    commands: Vec<(bool, String)>,
    nodes: usize,
    /// Open process substitutions around the current node.
    processes: usize,
}

pub(super) fn analyze(src: &str) -> Analysis {
    let mut walker = Walker::default();
    let literal = walker.top(src);
    let Ok(literal) = literal else {
        return Analysis {
            units: Vec::new(),
            inner: Vec::new(),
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
        literal: literal.is_some(),
        unanalyzable: false,
    }
}

fn options(extglob: bool) -> ParserOptions {
    ParserOptions {
        enable_extended_globbing: extglob,
        ..ParserOptions::default()
    }
}

/// Parses `src` with extglob off, as `bash -c` starts, and on, as after
/// `shopt -s extglob`; at least one must succeed. Extglob changes only the
/// tokens, so equal token streams are parsed once.
fn parse(src: &str, depth: usize) -> Scan<Vec<(bool, Vec<Token>, ast::Program)>> {
    if depth > MAX_SHELL_DEPTH {
        return Err(Unanalyzable);
    }
    let mut parsed: Vec<(bool, Vec<Token>, ast::Program)> = Vec::new();
    for extglob in [false, true] {
        let opts = options(extglob);
        let Ok(tokens) = uncached_tokenize_str(src, &opts.tokenizer_options()) else {
            continue;
        };
        if parsed.iter().any(|(_, seen, _)| same_tokens(seen, &tokens)) {
            continue;
        }
        check_tokens(src, &tokens)?;
        if let Ok(program) = parse_tokens(&tokens, &opts) {
            parsed.push((extglob, tokens, program));
        }
    }
    if parsed.is_empty() {
        return Err(Unanalyzable);
    }
    Ok(parsed)
}

fn same_tokens(a: &[Token], b: &[Token]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|pair| match pair {
            (Token::Operator(x, l), Token::Operator(y, r))
            | (Token::Word(x, l), Token::Word(y, r)) => {
                x == y
                    && l.start.byte_offset == r.start.byte_offset
                    && l.end.byte_offset == r.end.byte_offset
            }
            _ => false,
        })
}

/// Checks text before a word parser reads it: the deepest run of unclosed
/// brackets, ignoring quotes so that it never undercounts.
fn check_nesting(text: &str) -> Scan {
    let (mut depth, mut max) = (0usize, 0);
    for b in text.bytes() {
        match b {
            b'(' | b'{' | b'[' => {
                depth += 1;
                max = max.max(depth);
            }
            b')' | b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    if max > MAX_SHELL_NESTING {
        return Err(Unanalyzable);
    }
    Ok(())
}

/// Token checks before parsing: the parser limits, and token sequences where
/// Bash reads a different command than `brush-parser`.
fn check_tokens(src: &str, tokens: &[Token]) -> Scan {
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
    let (mut nesting, mut max_nesting) = (0usize, 0);
    let (mut cases, mut max_cases, mut total_cases) = (0usize, 0, 0);
    let (mut tests, mut test_parens, mut end) = (0usize, 0usize, 0);
    // The nesting level outside an open compound assignment `name=(...)`.
    let mut array = None;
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
        let w = match t {
            Token::Operator(o, _) => {
                match o.as_str() {
                    "(" => {
                        if array.is_none()
                            && matches!(tokens.get(i.wrapping_sub(1)),
                                Some(Token::Word(name, l)) if name.ends_with('=') && l.end.byte_offset == start)
                        {
                            array = Some(nesting);
                        }
                        test_parens += usize::from(tests > 0);
                        nesting += 1;
                    }
                    ")" => {
                        nesting = nesting.saturating_sub(1);
                        test_parens = test_parens.saturating_sub(1);
                        if array == Some(nesting) {
                            array = None;
                        }
                    }
                    // Bash reads `<<` inside `[[ ]]` as part of a word.
                    "<<" | "<<-" | "<<<" if tests > 0 => return Err(Unanalyzable),
                    _ => {}
                }
                max_nesting = max_nesting.max(nesting);
                continue;
            }
            Token::Word(w, _) => w.as_str(),
        };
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
        match w {
            "case"
                if matches!(tokens.get(i + 1), Some(Token::Word(..)))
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
                nesting += 1;
            }
            "esac" => {
                cases = cases.saturating_sub(1);
                nesting = nesting.saturating_sub(1);
            }
            "[[" => tests += 1,
            // Inside a parenthesized test group Bash does not end the test at `]]`.
            "]]" if test_parens > 0 => return Err(Unanalyzable),
            "]]" => tests = tests.saturating_sub(1),
            "{" | "if" | "while" | "until" | "for" | "select" => nesting += 1,
            "}" | "fi" | "done" => nesting = nesting.saturating_sub(1),
            _ => {}
        }
        max_nesting = max_nesting.max(nesting);
    }
    if risky_comment(end, src.len(), tests)
        || max_nesting > MAX_SHELL_NESTING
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
        {
            return None;
        }
    }
    let (start, end) = (first.loc.as_ref()?, words.last()?.loc.as_ref()?);
    src.get(start.start.byte_offset..end.end.byte_offset)
        .map(str::to_owned)
}

fn literal_word(value: &str) -> bool {
    const META: &[char] = &[
        '*', '?', '[', ']', '{', '}', '\\', '~', '#', '$', '`', '<', '>', '(', ')', '|', '&', ';',
        '!', '\'', '"',
    ];
    let Ok(pieces) = word::parse(value, &options(false)) else {
        return false;
    };
    pieces.iter().all(|p| match &p.piece {
        WordPiece::Text(t) => !t.contains(META) && !t.chars().any(char::is_control),
        WordPiece::SingleQuotedText(_) => true,
        WordPiece::DoubleQuotedSequence(inner) => {
            value
                .get(p.start_index..p.end_index)
                .is_some_and(|raw| !raw.contains(['\\', '$', '`']))
                && inner.iter().all(|i| matches!(i.piece, WordPiece::Text(_)))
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

    /// Walks every parse of the top-level script and returns the literal units.
    fn top(&mut self, src: &str) -> Scan<Option<Vec<String>>> {
        if src.len() > MAX_SHELL_BYTES {
            return Err(Unanalyzable);
        }
        let mut literal = None;
        for (extglob, tokens, program) in parse(src, 0)? {
            self.program(&program, true, 0)?;
            if !extglob {
                literal = literal_units(src, &tokens, &program);
            }
        }
        Ok(literal)
    }

    fn script(&mut self, src: &str, depth: usize) -> Scan {
        for (_, _, program) in parse(src, depth)? {
            self.program(&program, false, depth)?;
        }
        Ok(())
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
            self.command(cmd, top, depth)?;
        }
        Ok(())
    }

    fn command(&mut self, cmd: &ast::Command, top: bool, depth: usize) -> Scan {
        self.tick()?;
        match cmd {
            ast::Command::Simple(simple) => self.simple(simple, top, depth),
            ast::Command::Compound(compound, redirects) => {
                self.compound(compound, depth)?;
                self.redirects(redirects.as_ref(), depth)
            }
            ast::Command::Function(f) => {
                self.word(&f.fname.value, depth)?;
                self.compound(&f.body.0, depth)?;
                self.redirects(f.body.1.as_ref(), depth)
            }
        }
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
            C::Coprocess(c) => {
                if let Some(name) = &c.name {
                    self.word(&name.value, depth)?;
                }
                self.command(&c.body, false, depth)
            }
            C::ExtendedTest(t) => self.test(&t.expr, depth),
        }
    }

    fn test(&mut self, expr: &ast::ExtendedTestExpr, depth: usize) -> Scan {
        use ast::ExtendedTestExpr as T;
        match expr {
            T::And(a, b) | T::Or(a, b) => {
                self.test(a, depth)?;
                self.test(b, depth)
            }
            T::Not(e) | T::Parenthesized(e) => self.test(e, depth),
            T::UnaryTest(_, w) => self.word(&w.value, depth),
            T::BinaryTest(op, a, b) => {
                // Bash counts parentheses of a regex across expansions and
                // `]]`, so an unbalanced regex ends elsewhere.
                if matches!(op, ast::BinaryPredicate::StringMatchesRegex)
                    && b.value.matches('(').count() != b.value.matches(')').count()
                {
                    return Err(Unanalyzable);
                }
                self.word(&a.value, depth)?;
                self.word(&b.value, depth)
            }
        }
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
            ast::IoRedirect::File(_, _, target) => match target {
                T::Filename(w) | T::Duplicate(w) => self.word(&w.value, depth),
                T::Fd(_) => Ok(()),
                T::ProcessSubstitution(_, s) => self.process(s, depth),
            },
            ast::IoRedirect::HereDocument(_, doc) => self.heredoc(doc, depth),
            ast::IoRedirect::HereString(_, w) | ast::IoRedirect::OutputAndError(w, _) => {
                self.word(&w.value, depth)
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
        // Inside a substitution Bash also ends the body at a line that starts
        // with the delimiter and has a `)` after it.
        let tag = unquoted(&doc.here_end.value).unwrap_or_else(|| doc.here_end.value.clone());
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
        check_nesting(&doc.doc.value)?;
        let pieces =
            word::parse_heredoc(&doc.doc.value, &options(true)).map_err(|_| Unanalyzable)?;
        self.pieces(&doc.doc.value, &pieces, Quoting::HereDoc, depth)
    }

    fn simple(&mut self, simple: &ast::SimpleCommand, top: bool, depth: usize) -> Scan {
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
                I::Word(w) => {
                    self.word(&w.value, depth)?;
                    argv.push(w);
                }
                I::AssignmentWord(a, w) => {
                    self.assignment(a, depth)?;
                    // An assignment after the command name is an argument, as in `declare a=1`.
                    if !argv.is_empty() {
                        argv.push(w);
                    }
                }
                I::ProcessSubstitution(_, s) => self.process(s, depth)?,
            }
        }
        if argv.is_empty() {
            return Ok(());
        }
        let raw: Vec<&str> = argv.iter().map(|w| w.value.as_str()).collect();
        self.record(top, raw.join(" "));
        let plain: Vec<String> = raw
            .iter()
            .map(|w| unquoted(w).unwrap_or_else(|| (*w).to_owned()))
            .collect();
        self.record(false, plain.join(" "));
        // `time`, `time -p`, and `--` before a command name still run it, where
        // the parser reads them as the name (`! time cmd`, `time -- cmd`).
        let skip = plain
            .iter()
            .take_while(|w| matches!(w.as_str(), "time" | "-p" | "--"))
            .count();
        if plain.first().is_some_and(|w| w == "time" || w == "--") && skip < plain.len() {
            self.record(false, plain[skip..].join(" "));
        }
        Ok(())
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
            ast::AssignmentValue::Scalar(w) => self.word(&w.value, depth),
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

    fn word(&mut self, text: &str, depth: usize) -> Scan {
        check_nesting(text)?;
        let pieces = word::parse(text, &options(true)).map_err(|_| Unanalyzable)?;
        self.pieces(text, &pieces, Quoting::Unquoted, depth)
    }

    /// Arithmetic text, an array subscript, or a substring offset: Bash expands
    /// it like double-quoted text before evaluating it.
    fn arithmetic(&mut self, text: &str, depth: usize) -> Scan {
        // A `#` that is not a base (`16#ff`) means Bash may read the text as a
        // command substitution with a comment instead (`$(( #))`).
        let comment = text
            .char_indices()
            .any(|(i, c)| c == '#' && text[..i].chars().last().is_none_or(char::is_whitespace));
        if depth >= MAX_SHELL_DEPTH || comment {
            return Err(Unanalyzable);
        }
        check_nesting(text)?;
        let pieces = word::parse_heredoc(text, &options(true)).map_err(|_| Unanalyzable)?;
        self.pieces(text, &pieces, Quoting::HereDoc, depth + 1)
    }

    fn pieces(
        &mut self,
        src: &str,
        pieces: &[WordPieceWithSource],
        quoting: Quoting,
        depth: usize,
    ) -> Scan {
        for p in pieces {
            self.tick()?;
            match &p.piece {
                WordPiece::Text(t) => {
                    // `${` with no closing brace parses as text (reubeno/brush#540).
                    if t == "$" && src.get(p.end_index..).is_some_and(|r| r.starts_with('{')) {
                        return Err(Unanalyzable);
                    }
                    if quoting == Quoting::Unquoted && (t.contains("<(") || t.contains(">(")) {
                        return Err(Unanalyzable);
                    }
                }
                WordPiece::SingleQuotedText(_)
                | WordPiece::AnsiCQuotedText(_)
                | WordPiece::EscapeSequence(_)
                | WordPiece::TildeExpansion(_) => {}
                WordPiece::DoubleQuotedSequence(inner)
                | WordPiece::GettextDoubleQuotedSequence(inner) => {
                    self.pieces(src, inner, Quoting::Double, depth)?;
                }
                WordPiece::ParameterExpansion(expr) => self.parameter(expr, quoting, depth)?,
                WordPiece::CommandSubstitution(body) => self.script(body, depth + 1)?,
                WordPiece::BackquotedCommandSubstitution(body) if quoting == Quoting::Unquoted => {
                    self.script(body, depth + 1)?;
                }
                WordPiece::BackquotedCommandSubstitution(body) => {
                    // In quoted text Bash may also drop the backslash of `\"`
                    // and other escapes; read the body both ways.
                    let bare = strip_escapes(body);
                    let raw = self.script(body, depth + 1);
                    if bare == *body || self.script(&bare, depth + 1).is_err() {
                        raw?;
                    }
                }
                WordPiece::ArithmeticExpression(e) => self.arithmetic(&e.value, depth)?,
            }
        }
        Ok(())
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
        check_nesting(text)?;
        let opts = options(true);
        let pieces = match quoting {
            Quoting::Unquoted => word::parse(text, &opts),
            Quoting::Double => word::parse_double_quoted_text(
                text,
                DoubleQuotedTextKind::WordInDoubleQuotes,
                &opts,
            ),
            Quoting::HereDoc => word::parse_double_quoted_text(
                text,
                DoubleQuotedTextKind::WordInHereDocOrPrompt,
                &opts,
            ),
        }
        .map_err(|_| Unanalyzable)?;
        // Bash can rescan the decoded text of quotes in these words, so `<(`,
        // `$(`, or a backquote assembled from quoted parts may still run.
        let mut flat = String::new();
        flatten(&pieces, &mut flat)?;
        flat.retain(|c| c != '\'' && c != '"');
        if ["<(", ">(", "$(", "\0(", "`"]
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

/// `text` with the backslash of every escape removed.
fn strip_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            out.extend(chars.next());
        } else {
            out.push(c);
        }
    }
    out
}

/// The value of a word that is only literal text and quotes.
fn unquoted(value: &str) -> Option<String> {
    let pieces = word::parse(value, &options(true)).ok()?;
    let mut out = String::new();
    for p in &pieces {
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
