//! Whether a Bash command only reads, and which files it names, decided on the syntax tree of
//! [`super::shell_ast`].
//!
//! There is an answer only when every part is known: simple commands joined by `;`, `&&`, `||`,
//! `|`, groups and subshells; programs, options and operands that [`program`] lists; output
//! that goes nowhere but to the caller or `/dev/null`. An option that is not listed, and
//! anything that is only known at run time (variables, substitutions, here-documents, loops),
//! gives `None`, which means "unknown" and not "writes". So add an option only after checking
//! that neither GNU nor BSD lets it write, run a program, use the network, or read a file whose
//! name is not in the command.
//!
//! Which files are private is for the caller to decide.
//!
//! Trusted: the programs on `PATH`, the environment, and Git's configuration (a repository's
//! `core.fsmonitor` or `diff.external` names a program that `git status` or `git diff` runs).

use brush_parser::{ast, word, word::ParameterExpr, word::WordPiece, word::WordPieceWithSource};

use super::shell_ast;

/// More paths than this are not worth checking.
const MAX_READS: usize = 512;

/// A path that a command names.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CommandRead {
    /// Absolute, below the home directory (`~`, `~/…`), or relative to where the command starts.
    pub path: String,
    /// The shell expands the wildcards in it.
    pub glob: bool,
    /// The command may print the contents of everything below it.
    pub contents_below: bool,
}

/// The paths that `command`, run by `bash -c`, names, or `None` unless it is known to only
/// read. A wildcard counts as names of files: the caller must refuse a match that starts with
/// `-`, which the program would take for an option.
pub fn command_reads(command: &str) -> Option<Vec<CommandRead>> {
    let program = shell_ast::checked(command)?;
    let mut reads = Reads {
        dirs: vec![Place::here()],
        found: Vec::new(),
    };
    (!program.complete_commands.is_empty()
        && program.complete_commands.iter().all(|l| reads.list(l))
        && reads.found.len() < MAX_READS)
        .then_some(reads.found)
}

/// A path before it is written out.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Place {
    /// `text` is below the home directory.
    home: bool,
    text: String,
    glob: bool,
}

impl Place {
    fn here() -> Self {
        Self {
            home: false,
            text: ".".to_owned(),
            glob: false,
        }
    }

    /// `self` as seen from `dir`.
    fn from(&self, dir: &Self) -> Self {
        if self.home || self.text.starts_with('/') || *dir == Self::here() {
            return self.clone();
        }
        if *self == Self::here() {
            return dir.clone();
        }
        let slash = if dir.text.is_empty() || dir.text.ends_with('/') {
            ""
        } else {
            "/"
        };
        Self {
            home: dir.home,
            text: format!("{}{slash}{}", dir.text, self.text),
            glob: self.glob || dir.glob,
        }
    }

    fn written(&self) -> String {
        match (self.home, self.text.as_str()) {
            (true, "") => "~".to_owned(),
            (true, text) => format!("~/{text}"),
            // A name, which the shell does not expand.
            (false, text) if text.starts_with('~') => format!("./{text}"),
            (false, text) => text.to_owned(),
        }
    }
}

struct Reads {
    /// Where the next command may run.
    dirs: Vec<Place>,
    found: Vec<CommandRead>,
}

impl Reads {
    fn list(&mut self, list: &ast::CompoundList) -> bool {
        list.0.iter().all(|item| {
            if !matches!(item.1, ast::SeparatorOperator::Sequence) {
                return false;
            }
            // What follows `cd a &&` runs in `a`, and what follows `cd a ||` does not.
            let Some((mut done, mut failed)) = self.pipeline(&item.0.first) else {
                return false;
            };
            for next in &item.0.additional {
                let (ast::AndOr::And(pipeline) | ast::AndOr::Or(pipeline)) = next;
                let and = matches!(next, ast::AndOr::And(_));
                self.dirs = if and { done.clone() } else { failed.clone() };
                let Some((now_done, now_failed)) = self.pipeline(pipeline) else {
                    return false;
                };
                if and {
                    done = now_done;
                    failed = union(failed, now_failed);
                } else {
                    done = union(done, now_done);
                    failed = now_failed;
                }
            }
            self.dirs = union(done, failed);
            self.dirs.len() <= 16
        })
    }

    /// Where the shell may be after `pipeline` succeeds, and after it fails.
    fn pipeline(&mut self, pipeline: &ast::Pipeline) -> Option<(Vec<Place>, Vec<Place>)> {
        let before = self.dirs.clone();
        let mut after = before.clone();
        for command in &pipeline.seq {
            self.dirs.clone_from(&before);
            if !self.command(command) {
                return None;
            }
            after = union(after, self.dirs.clone());
        }
        match pipeline.seq.as_slice() {
            [ast::Command::Simple(_)] if !pipeline.bang => Some((self.dirs.clone(), before)),
            _ => Some((after.clone(), after)),
        }
    }

    fn command(&mut self, command: &ast::Command) -> bool {
        use ast::CompoundCommand as C;
        match command {
            ast::Command::Simple(simple) => self.simple(simple).is_some(),
            ast::Command::Compound(compound, redirects) => {
                redirects
                    .iter()
                    .flat_map(|r| &r.0)
                    .all(|r| self.redirect(r))
                    && match compound {
                        C::BraceGroup(group) => self.list(&group.list),
                        C::Subshell(shell) => self.list(&shell.list),
                        _ => false,
                    }
            }
            ast::Command::Function(_) => false,
        }
    }

    fn simple(&mut self, simple: &ast::SimpleCommand) -> Option<()> {
        use ast::CommandPrefixOrSuffixItem as I;
        // A redirection may stand before the command name; an assignment there changes what
        // runs.
        for item in simple.prefix.iter().flat_map(|p| &p.0) {
            match item {
                I::IoRedirect(r) if self.redirect(r) => {}
                _ => return None,
            }
        }
        let name = arg(&simple.word_or_name.as_ref()?.value).filter(|name| name.plain)?;
        let mut args = Vec::new();
        for item in simple.suffix.iter().flat_map(|s| &s.0) {
            match item {
                I::IoRedirect(r) => self.redirect(r).then_some(())?,
                // `a=1` after the name is an argument like any other.
                I::Word(w) | I::AssignmentWord(_, w) => args.push(arg(&w.value)?),
                I::ProcessSubstitution(..) => return None,
            }
        }
        let (mut name, mut args) = (name.text.as_str(), args.as_slice());
        if name == "cd" {
            return self.change_directory(args);
        }
        if base_name(name) == "timeout"
            && let [limit, program, rest @ ..] = args
        {
            let digits = limit.text.trim_end_matches(['s', 'm', 'h', 'd']);
            if !is_number(digits) || !program.plain {
                return None;
            }
            (name, args) = (&program.text, rest);
        }
        let mut dirs = self.dirs.clone();
        let reads = if base_name(name) == "git" {
            let mut rest = args;
            loop {
                match rest {
                    [option, dir, more @ ..] if option.text == "-C" => {
                        let dir = dir.directory()?;
                        dirs = dirs.iter().map(|d| dir.from(d)).collect();
                        rest = more;
                    }
                    [option, more @ ..]
                        if matches!(
                            option.text.as_str(),
                            "--no-pager" | "-P" | "--no-optional-locks"
                        ) =>
                    {
                        rest = more;
                    }
                    _ => break,
                }
            }
            git(rest)?
        } else {
            program(base_name(name), args)?
        };
        self.add(&dirs, &reads);
        (self.found.len() < MAX_READS).then_some(())
    }

    fn change_directory(&mut self, args: &[Arg]) -> Option<()> {
        let target = match args {
            [] => Place {
                home: true,
                text: String::new(),
                glob: false,
            },
            [dir] if !dir.text.starts_with('-') => dir.directory()?,
            _ => return None,
        };
        // The shell takes `..` back along the path by which it came, which only it knows.
        if target.text.split('/').any(|part| part == "..") {
            return None;
        }
        let reads = Files {
            places: vec![target.clone()],
            contents_below: false,
        };
        let dirs = self.dirs.clone();
        self.add(&dirs, &reads);
        self.dirs = dirs.iter().map(|dir| target.from(dir)).collect();
        Some(())
    }

    fn add(&mut self, dirs: &[Place], files: &Files) {
        for place in &files.places {
            for dir in dirs {
                let place = place.from(dir);
                let read = CommandRead {
                    path: place.written(),
                    glob: place.glob,
                    contents_below: files.contents_below,
                };
                if self.found.len() < MAX_READS && !self.found.contains(&read) {
                    self.found.push(read);
                }
            }
        }
    }

    /// Output to `/dev/null` or another descriptor, and input from a file that is no device
    /// (Bash itself connects to `/dev/tcp/<host>/<port>`).
    fn redirect(&mut self, r: &ast::IoRedirect) -> bool {
        use ast::{IoFileRedirectKind as K, IoFileRedirectTarget as T};
        let null = |w: &ast::Word| w.value == "/dev/null";
        match r {
            ast::IoRedirect::File(_, kind, target) => match (kind, target) {
                (K::Read, T::Filename(w)) if null(w) => true,
                (K::Read, T::Filename(w)) => {
                    let Some(file) = arg(&w.value).filter(|a| {
                        !a.glob && !a.text.split('/').any(|part| part == "dev" || part == "..")
                    }) else {
                        return false;
                    };
                    let files = Files {
                        places: vec![file.place()],
                        contents_below: false,
                    };
                    let dirs = self.dirs.clone();
                    self.add(&dirs, &files);
                    true
                }
                (K::Write | K::Append | K::Clobber, T::Filename(w)) => null(w),
                (K::DuplicateInput | K::DuplicateOutput, T::Duplicate(w)) => {
                    let fd = w.value.strip_suffix('-').unwrap_or(&w.value);
                    fd.bytes().all(|b| b.is_ascii_digit())
                }
                (K::DuplicateInput | K::DuplicateOutput, T::Fd(_)) => true,
                _ => false,
            },
            ast::IoRedirect::OutputAndError(w, _) => null(w),
            ast::IoRedirect::HereString(_, w) => arg(&w.value).is_some(),
            ast::IoRedirect::HereDocument(..) => false,
        }
    }
}

fn union(mut dirs: Vec<Place>, more: Vec<Place>) -> Vec<Place> {
    for dir in more {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

fn base_name(name: &str) -> &str {
    ["/bin/", "/usr/bin/"]
        .iter()
        .find_map(|dir| name.strip_prefix(dir))
        .unwrap_or(name)
}

fn is_number(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_digit())
        && text.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

/// A word whose value is known but for wildcards and the home directory, written `~`.
#[derive(Debug)]
struct Arg {
    text: String,
    /// Has an unquoted wildcard.
    glob: bool,
    /// Unquoted literal text.
    plain: bool,
    /// The `~` at the start of `text` is the home directory.
    home: bool,
}

impl Arg {
    fn quoted(text: String) -> Self {
        Self {
            text,
            glob: false,
            plain: false,
            home: false,
        }
    }

    fn place(&self) -> Place {
        let text = match self.home {
            true => self.text[1..].trim_start_matches('/'),
            false => self.text.as_str(),
        };
        Place {
            home: self.home,
            text: text.to_owned(),
            glob: self.glob,
        }
    }

    /// The word as one directory to change to.
    fn directory(&self) -> Option<Place> {
        (!self.glob && !self.text.is_empty()).then(|| self.place())
    }
}

fn arg(raw: &str) -> Option<Arg> {
    let pieces = word::parse(raw, &shell_ast::options()).ok()?;
    if shell_ast::brace_expansion(raw, &pieces).is_some() {
        return None;
    }
    let pieces: Vec<&WordPiece> = pieces.iter().map(|p| &p.piece).collect();
    let quoted = |p: &WordPiece| {
        matches!(
            p,
            WordPiece::SingleQuotedText(_) | WordPiece::DoubleQuotedSequence(_)
        )
    };
    match pieces.as_slice() {
        [one] if quoted(one) => quote(one),
        // `-F'|'`, `--include='*.rs'`: quotes only where the value of an option starts.
        [WordPiece::Text(option), value] if quoted(value) => {
            let short = option.len() == 2 && option.as_bytes()[1].is_ascii_alphanumeric();
            let long = option.strip_suffix('=').is_some_and(|name| {
                name.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            });
            (option.starts_with('-') && (short || long)).then_some(())?;
            let value = quote(value).filter(|value| !value.home)?;
            Some(Arg::quoted(format!("{option}{}", value.text)))
        }
        pieces => unquoted(pieces),
    }
}

fn unquoted(pieces: &[&WordPiece]) -> Option<Arg> {
    let mut arg = Arg {
        plain: true,
        ..Arg::quoted(String::new())
    };
    for (i, piece) in pieces.iter().enumerate() {
        match piece {
            WordPiece::Text(t) => {
                if t.chars().any(|c| c.is_control() || c == '$') {
                    return None;
                }
                arg.glob |= t.contains(['*', '?', '[']);
                arg.text.push_str(t);
            }
            WordPiece::EscapeSequence(e) => {
                let c = e.strip_prefix('\\')?;
                if c.is_empty() || !c.bytes().all(|b| b.is_ascii_punctuation()) || c == "/" {
                    return None;
                }
                arg.plain = false;
                arg.text.push_str(c);
            }
            WordPiece::TildeExpansion(word::TildeExpr::Home) if i == 0 => {
                arg.plain = false;
                arg.home = true;
                arg.text.push('~');
            }
            _ => return None,
        }
    }
    // Bash expands the tilde of an argument that looks like an assignment: `a=~/x`, `a=b:~/x`.
    if arg.text.contains("=~") || arg.text.contains(":~") {
        return None;
    }
    below_home(arg)
}

/// `$HOME` counts only in double quotes: elsewhere the shell splits its value into words.
fn quote(piece: &WordPiece) -> Option<Arg> {
    match piece {
        WordPiece::SingleQuotedText(t) => Some(Arg::quoted(t.clone())),
        WordPiece::DoubleQuotedSequence(inner) => {
            let mut arg = Arg::quoted(String::new());
            for (i, WordPieceWithSource { piece, .. }) in inner.iter().enumerate() {
                match piece {
                    WordPiece::Text(t) => arg.text.push_str(t),
                    WordPiece::EscapeSequence(e) if !e.contains('\n') => {
                        arg.text.push_str(e.strip_prefix('\\')?);
                    }
                    WordPiece::ParameterExpansion(e) if i == 0 && is_home(e) => {
                        arg.home = true;
                        arg.text.push('~');
                    }
                    _ => return None,
                }
            }
            below_home(arg)
        }
        _ => None,
    }
}

/// `$HOME.old` is not below the home directory, so `~` cannot stand for it.
fn below_home(arg: Arg) -> Option<Arg> {
    (!arg.home || arg.text == "~" || arg.text.starts_with("~/")).then_some(arg)
}

/// No accepted command sets it.
fn is_home(e: &ParameterExpr) -> bool {
    matches!(e, ParameterExpr::Parameter {
        parameter: word::Parameter::Named(name),
        indirect: false,
    } if name == "HOME")
}

/// The options that a program may be given. Any other is unknown.
#[derive(Clone, Copy, Default)]
struct Options {
    /// Letters that take no value.
    flags: &'static str,
    /// Letters that take one, in the same word or the next. GNU, BSD and Git disagree on some,
    /// so a value in the next word is also taken for a file.
    values: &'static str,
    /// Letters that take the next word, whatever follows in their own: `tree -Lo 2 out` is
    /// `-L 2 -o out`. A number may follow, as in `-L2`.
    apart: &'static str,
    /// Letters that take one only in the same word.
    attached: &'static str,
    /// Long names, separated by spaces.
    long: &'static str,
    /// Long options that take a value after `=`. One in the next word is unknown: whether it
    /// belongs to the option differs between programs.
    long_values: &'static str,
    /// `-20`.
    number: bool,
    /// Options stand before the operands: some versions take a later one for a file.
    first: bool,
}

struct Parsed<'a> {
    /// Letters and long names, and the values of those that take one.
    options: Vec<(&'a str, Option<&'a str>)>,
    operands: Vec<&'a Arg>,
    /// Values in a word of their own, and options after an operand: a program that expects its
    /// options first takes them for files.
    separate: Vec<&'a Arg>,
}

impl Parsed<'_> {
    fn has(&self, names: &[&str]) -> bool {
        self.options.iter().any(|(name, _)| names.contains(name))
    }
}

impl Options {
    fn parse<'a>(&self, args: &'a [Arg]) -> Option<Parsed<'a>> {
        let mut parsed = Parsed {
            options: Vec::new(),
            operands: Vec::new(),
            separate: Vec::new(),
        };
        let mut args = args.iter();
        while let Some(a) = args.next() {
            let text = a.text.as_str();
            if text.starts_with('-') && text != "-" && !parsed.operands.is_empty() {
                if self.first {
                    return None;
                }
                parsed.separate.push(a);
            }
            if text == "--" {
                parsed.operands.extend(args.by_ref());
                break;
            }
            if text == "-" || !text.starts_with('-') {
                parsed.operands.push(a);
                continue;
            }
            // A wildcard in an option may add words. Those of `--include=*.rs` are the same option.
            let filter = ["--include=", "--exclude=", "--exclude-dir="];
            if a.glob && !filter.iter().any(|name| text.starts_with(name)) {
                return None;
            }
            if let Some(long) = text.strip_prefix("--") {
                let listed = |names: &str, name: &str| names.split_whitespace().any(|n| n == name);
                parsed.options.push(match long.split_once('=') {
                    Some((name, value)) if listed(self.long_values, name) => (name, Some(value)),
                    None if listed(self.long, long) => (long, None),
                    _ => return None,
                });
                continue;
            }
            let cluster = &text[1..];
            if self.number && cluster.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            for (i, letter) in cluster.char_indices() {
                let end = i + letter.len_utf8();
                let name = &cluster[i..end];
                if self.flags.contains(letter) {
                    parsed.options.push((name, None));
                } else if self.values.contains(letter) || self.apart.contains(letter) {
                    let rest = &cluster[end..];
                    if self.apart.contains(letter) && !rest.bytes().all(|b| b.is_ascii_digit()) {
                        return None;
                    }
                    if !rest.is_empty() {
                        parsed.options.push((name, Some(rest)));
                        break;
                    }
                    // What looks like an option may be one.
                    let value = args
                        .next()
                        .filter(|v| !v.glob && (v.text == "-" || !v.text.starts_with('-')))?;
                    parsed.options.push((name, Some(&value.text)));
                    parsed.separate.push(value);
                    break;
                } else if self.attached.contains(letter) {
                    parsed.options.push((name, Some(&cluster[end..])));
                    break;
                } else {
                    return None;
                }
            }
        }
        Some(parsed)
    }
}

/// What a program reads by name.
#[derive(Default)]
struct Files {
    places: Vec<Place>,
    contents_below: bool,
}

/// `-` too: `head`, `tail` and `sed` of BSD open a file of that name.
fn files(operands: &[&Arg]) -> Files {
    Files {
        places: operands.iter().map(|a| a.place()).collect(),
        contents_below: false,
    }
}

impl Files {
    /// With the values that some version of the program may take for files.
    fn and(mut self, values: &[&Arg]) -> Self {
        self.places.extend(files(values).places);
        self
    }
}

/// `operands`, or the current directory without any.
fn files_or_here(operands: &[&Arg]) -> Files {
    let mut files = files(operands);
    if files.places.is_empty() {
        files.places.push(Place::here());
    }
    files
}

/// Operands that are text and no files.
fn text(operands: &[&Arg]) -> Option<Files> {
    operands.iter().all(|a| !a.glob).then(Files::default)
}

/// What `name` reads, or `None` unless `args` are known to make it do nothing else.
fn program(name: &str, args: &[Arg]) -> Option<Files> {
    let options = match name {
        // Arguments that are no options.
        "echo" => return text(&args.iter().collect::<Vec<_>>()),
        "true" | "false" | ":" | "whoami" | "nproc" | "uptime" => {
            return args.is_empty().then(Files::default);
        }
        "sleep" | "exit" => {
            return args.iter().all(|a| is_number(&a.text)).then(Files::default);
        }
        "[" | "test" => {
            // `-v` evaluates an array subscript.
            let known = !args.iter().any(|a| matches!(a.text.as_str(), "-v" | "-R"));
            return text(&args.iter().collect::<Vec<_>>()).filter(|_| known);
        }
        "printf" => return printf(args),
        "command" => {
            let [option, names @ ..] = args else {
                return None;
            };
            let asks = matches!(option.text.as_str(), "-v" | "-V");
            return text(&names.iter().collect::<Vec<_>>()).filter(|_| asks);
        }
        "set" => {
            let known = args.iter().all(|a| {
                a.text == "pipefail"
                    || a.text.strip_prefix(['-', '+']).is_some_and(|flags| {
                        !flags.is_empty() && flags.bytes().all(|b| b"euxo".contains(&b))
                    })
            });
            return (known && !args.is_empty()).then(Files::default);
        }
        "date" => return date(args),
        "ps" => return ps(args),
        "find" => return find(args),
        "sed" => return sed(args),
        "jq" => return jq(args),
        "grep" | "egrep" | "fgrep" => return grep(args),
        "rg" => return rg(args),
        "cat" => Options {
            flags: "AbeEnstTuv",
            ..Options::default()
        },
        "head" | "tail" => Options {
            flags: if name == "tail" { "qvrfF" } else { "qv" },
            values: "nc",
            long_values: "lines bytes",
            number: true,
            ..Options::default()
        },
        "wc" => Options {
            flags: "clmwL",
            long: "lines words bytes chars",
            ..Options::default()
        },
        "ls" => Options {
            flags: "1aAbcCdfFgGhHiklLmnopqrRsStuUxX",
            long: "all almost-all color directory full-time group-directories-first human-readable \
 recursive reverse",
            long_values: "color sort time",
            ..Options::default()
        },
        "tree" => Options {
            flags: "aACdDfFhiNpsu",
            apart: "LIP",
            long: "dirsfirst du gitignore noreport prune",
            ..Options::default()
        },
        "du" => Options {
            flags: "achHkLmsSx",
            values: "d",
            long: "all apparent-size human-readable summarize total",
            long_values: "max-depth exclude",
            ..Options::default()
        },
        "df" => Options {
            flags: "ahHiklmPT",
            ..Options::default()
        },
        // `-f` and `-t` take a format in BSD, which then counts as a file.
        "stat" => Options {
            flags: "fFlLnqtx",
            values: "c",
            long: "dereference terse",
            long_values: "format printf",
            ..Options::default()
        },
        "file" => Options {
            flags: "bhiIkL",
            long: "brief mime mime-type",
            ..Options::default()
        },
        "sort" => Options {
            flags: "bdfghiMnrRsuVz",
            values: "kt",
            long: "general-numeric-sort human-numeric-sort ignore-case numeric-sort reverse stable \
 unique version-sort",
            long_values: "field-separator key",
            ..Options::default()
        },
        "uniq" => Options {
            flags: "cdDiu",
            values: "fsw",
            long: "count ignore-case repeated unique",
            first: true,
            ..Options::default()
        },
        "cut" => Options {
            flags: "ns",
            values: "bcdf",
            long: "complement only-delimited",
            long_values: "bytes characters delimiter fields",
            ..Options::default()
        },
        "tr" => Options {
            flags: "cCdst",
            ..Options::default()
        },
        "diff" => Options {
            flags: "abBcdEiNpqrstuwyZ",
            values: "CUxW",
            long: "brief color ignore-all-space ignore-blank-lines ignore-space-change new-file \
 recursive report-identical-files side-by-side unified",
            long_values: "color exclude unified",
            ..Options::default()
        },
        "cmp" => Options {
            flags: "bls",
            ..Options::default()
        },
        "comm" => Options {
            flags: "123i",
            ..Options::default()
        },
        "md5sum" | "sha1sum" | "sha256sum" | "sha512sum" | "tac" => Options::default(),
        // `-a1c` is `-a 1 -c`.
        "shasum" => Options {
            apart: "a",
            ..Options::default()
        },
        "realpath" => Options {
            flags: "eLmPqs",
            ..Options::default()
        },
        "readlink" => Options {
            flags: "efmn",
            ..Options::default()
        },
        "basename" => Options {
            flags: "a",
            values: "s",
            ..Options::default()
        },
        "dirname" => Options::default(),
        "which" => Options {
            flags: "a",
            ..Options::default()
        },
        "type" => Options {
            flags: "afptP",
            ..Options::default()
        },
        "pwd" => Options {
            flags: "LP",
            ..Options::default()
        },
        "id" => Options {
            flags: "Ggnru",
            ..Options::default()
        },
        "uname" => Options {
            flags: "aimnoprsv",
            ..Options::default()
        },
        "free" => Options {
            flags: "bghkmtw",
            ..Options::default()
        },
        "seq" => Options {
            flags: "w",
            values: "s",
            ..Options::default()
        },
        "pgrep" => Options {
            flags: "afilnovx",
            values: "gPu",
            long: "exact full list-full list-name newest oldest",
            ..Options::default()
        },
        _ => return None,
    };
    // Perl takes `+c` for `-c`.
    if name == "shasum" && args.iter().any(|a| a.text.starts_with('+')) {
        return None;
    }
    let parsed = options.parse(args)?;
    let operands = parsed.operands.as_slice();
    let read = match name {
        "tr" | "basename" | "dirname" | "which" | "type" | "pwd" | "id" | "uname" | "free"
        | "seq" | "pgrep" => text(operands),
        "ls" | "tree" | "du" => Some(files_or_here(operands)),
        // It compares the files in two directories.
        "diff" => Some(Files {
            contents_below: true,
            ..files(operands)
        }),
        // The second file is the output.
        "uniq" => match operands {
            [] => Some(Files::default()),
            [file] if !file.glob => Some(files(operands)),
            _ => None,
        },
        _ => Some(files(operands)),
    }?;
    Some(read.and(&parsed.separate))
}

/// `-v` and `%n` set a variable such as `PATH`.
fn printf(args: &[Arg]) -> Option<Files> {
    let sets = |a: &Arg| {
        a.text.split('%').skip(1).any(|rest| {
            rest.trim_start_matches(|c: char| c.is_ascii_digit() || "-+ #0.*'$hlLjzt".contains(c))
                .starts_with('n')
        })
    };
    let format = args.first()?;
    if format.text != "--" && format.text.starts_with('-') || args.iter().any(sets) {
        return None;
    }
    text(&args.iter().collect::<Vec<_>>())
}

/// `date` sets the clock with `-s` or a bare operand.
fn date(args: &[Arg]) -> Option<Files> {
    let parsed = Options {
        flags: "uR",
        // The time of a file in GNU, seconds in BSD.
        values: "dr",
        long: "utc universal iso-8601 rfc-email",
        long_values: "date iso-8601 rfc-3339",
        ..Options::default()
    }
    .parse(args)?;
    let formats = parsed.operands.iter().all(|a| a.text.starts_with('+'));
    text(&parsed.operands)
        .filter(|_| formats)
        .map(|files| files.and(&parsed.separate))
}

fn ps(args: &[Arg]) -> Option<Files> {
    let bsd = |a: &&Arg| a.text.bytes().all(|b| b"afhjluwx".contains(&b));
    let parsed = Options {
        flags: "aAdefFHjlLMTwx",
        values: "gGoptuU",
        long: "forest no-headers no-heading",
        long_values: "cols format pid ppid sort",
        ..Options::default()
    }
    .parse(args)?;
    // After any error procps reads the whole command line again in BSD style, where `e` shows the
    // environment of the processes. So `e` stands only with what is no error.
    let clusters = || {
        args.iter()
            .filter_map(|a| a.text.strip_prefix('-'))
            .filter(|cluster| !cluster.starts_with('-'))
    };
    let environment = clusters().any(|c| c.contains('e'))
        && (!parsed.operands.is_empty()
            || !clusters().all(|c| {
                let letters = c.split_once('o').map_or(c, |(letters, _)| letters);
                letters.bytes().all(|b| b"Aefjlw".contains(&b))
            }));
    let formats = parsed
        .options
        .iter()
        .filter_map(|(_, value)| *value)
        .all(|value| !value.to_ascii_lowercase().contains("env"));
    (!environment && formats && parsed.operands.iter().all(bsd)).then(Files::default)
}

fn find(args: &[Arg]) -> Option<Files> {
    let paths = args
        .iter()
        .position(|a| a.text.starts_with('-') || matches!(a.text.as_str(), "(" | ")" | "!" | ","))
        .unwrap_or(args.len());
    let (paths, tests) = args.split_at(paths);
    let mut files = files_or_here(&paths.iter().collect::<Vec<_>>());
    let mut tests = tests.iter();
    while let Some(test) = tests.next() {
        if test.glob {
            return None;
        }
        match test.text.as_str() {
            "(" | ")" | "!" | "-a" | "-and" | "-daystart" | "-depth" | "-empty" | "-executable"
            | "-false" | "-ls" | "-mount" | "-not" | "-o" | "-or" | "-print" | "-print0"
            | "-prune" | "-quit" | "-readable" | "-true" | "-writable" | "-xdev" => {}
            "-amin" | "-atime" | "-cmin" | "-ctime" | "-group" | "-iname" | "-ipath"
            | "-iregex" | "-links" | "-maxdepth" | "-mindepth" | "-mmin" | "-mtime" | "-name"
            | "-path" | "-perm" | "-printf" | "-regex" | "-regextype" | "-size" | "-type"
            | "-user" | "-wholename" => {
                tests.next().filter(|value| !value.glob)?;
            }
            "-newer" => files
                .places
                .push(tests.next().filter(|value| !value.glob)?.place()),
            _ => return None,
        }
    }
    Some(files)
}

/// A search for the first operand, unless an option gives the pattern, in the others.
fn search(parsed: &Parsed<'_>, has_pattern: bool, below: bool) -> Option<Files> {
    let operands = match (has_pattern, parsed.operands.as_slice()) {
        (true, operands) => operands,
        (false, [pattern, operands @ ..]) if !pattern.glob => operands,
        _ => return None,
    };
    let mut files = if below {
        files_or_here(operands)
    } else {
        files(operands)
    };
    files.contents_below = below;
    Some(files.and(&parsed.separate))
}

fn grep(args: &[Arg]) -> Option<Files> {
    let parsed = Options {
        flags: "abcEFGhHiIlLnoPqrRsvwx",
        values: "ABCem",
        long: "color count extended-regexp files-with-matches files-without-match fixed-strings \
 ignore-case invert-match line-number line-regexp no-filename no-messages \
 only-matching perl-regexp quiet recursive text with-filename word-regexp",
        long_values: "after-context before-context color context exclude exclude-dir include max-count \
 regexp",
        number: true,
        ..Options::default()
    }
    .parse(args)?;
    let below = parsed.has(&["r", "R", "recursive"]);
    search(&parsed, parsed.has(&["e", "regexp"]), below)
}

fn rg(args: &[Arg]) -> Option<Files> {
    let parsed = Options {
        flags: ".cFHhIilNnoPpqSsUuvwx",
        values: "ABCegjmMtT",
        long: "count count-matches files files-with-matches files-without-match fixed-strings \
 heading hidden ignore-case line-number multiline no-filename no-heading \
 no-ignore no-line-number no-messages only-matching smart-case stats trim vimgrep \
 with-filename word-regexp",
        long_values: "after-context before-context color context glob iglob max-columns max-count \
 max-depth regexp sort type type-not",
        ..Options::default()
    }
    .parse(args)?;
    search(&parsed, parsed.has(&["e", "regexp", "files"]), true)
}

fn jq(args: &[Arg]) -> Option<Files> {
    // `--arg name value` takes two words.
    let mut plain = Vec::new();
    let mut rest = args;
    while let [first, more @ ..] = rest {
        rest = match (first.text.as_str(), more) {
            ("--arg" | "--argjson", [name, value, more @ ..]) if !name.glob && !value.glob => more,
            ("--arg" | "--argjson", _) => return None,
            _ => {
                plain.push(first);
                more
            }
        };
    }
    let is_option = |a: &&&Arg| {
        a.text.strip_prefix("--").map_or_else(
            || {
                a.text.strip_prefix('-').is_some_and(|flags| {
                    !flags.is_empty() && flags.bytes().all(|b| b"acCejMnrRsS".contains(&b))
                })
            },
            |long| {
                [
                    "compact-output",
                    "exit-status",
                    "join-output",
                    "null-input",
                    "raw-input",
                    "raw-output",
                    "slurp",
                    "sort-keys",
                    "tab",
                ]
                .contains(&long)
            },
        )
    };
    let operands: Vec<&Arg> = plain.iter().filter(|a| !is_option(a)).copied().collect();
    let [filter, inputs @ ..] = operands.as_slice() else {
        return None;
    };
    // `env` and `$ENV` show the environment; the others read files that the filter names in its
    // own way.
    let code = filter.text.to_ascii_lowercase();
    let known = !filter.glob
        && !["env", "import", "include", "module"]
            .iter()
            .any(|word| code.contains(word))
        && operands.iter().all(|a| !a.text.starts_with('-'));
    known.then(|| files(inputs))
}

/// `sed` with scripts that only print, delete, quit or substitute.
fn sed(args: &[Arg]) -> Option<Files> {
    let parsed = Options {
        flags: "nEr",
        values: "e",
        long: "quiet regexp-extended silent",
        first: true,
        ..Options::default()
    }
    .parse(args)?;
    let mut scripts: Vec<&str> = parsed.options.iter().filter_map(|(_, v)| *v).collect();
    let mut operands = parsed.operands.as_slice();
    if scripts.is_empty() {
        let [script, rest @ ..] = operands else {
            return None;
        };
        if script.glob {
            return None;
        }
        scripts.push(&script.text);
        operands = rest;
    }
    scripts
        .iter()
        .all(|script| sed_script(script))
        .then(|| files(operands).and(&parsed.separate))
}

fn sed_script(script: &str) -> bool {
    let mut rest = script.trim();
    if rest.is_empty() || rest.contains('\n') {
        return false;
    }
    while !rest.is_empty() {
        let Some(after) = sed_command(rest) else {
            return false;
        };
        rest = after.trim_start();
        if !rest.is_empty() {
            let Some(next) = rest.strip_prefix(';') else {
                return false;
            };
            rest = next.trim_start();
        }
    }
    true
}

/// The rest of `s` after one command.
fn sed_command(s: &str) -> Option<&str> {
    let mut s = s;
    if let Some(rest) = sed_address(s)? {
        s = rest;
        if let Some(rest) = s.strip_prefix(',') {
            s = sed_address(rest.trim_start())??;
        }
    }
    s = s.trim_start();
    s = s.strip_prefix('!').unwrap_or(s).trim_start();
    let command = s.chars().next()?;
    let rest = &s[command.len_utf8()..];
    match command {
        'p' | 'd' | 'q' | '=' => Some(rest),
        's' => {
            let delimiter = rest.chars().next()?;
            if delimiter.is_alphanumeric() || delimiter.is_whitespace() || delimiter == '\\' {
                return None;
            }
            let rest = &rest[delimiter.len_utf8()..];
            let rest = sed_until(sed_pattern(rest, delimiter)?, delimiter)?;
            // Not `w` (writes a file) nor `e` (runs the result).
            Some(rest.trim_start_matches(|c: char| c.is_ascii_digit() || "gpIi".contains(c)))
        }
        _ => None,
    }
}

/// `Some(None)`: `s` starts with no address. `None`: with one that is not understood.
#[allow(clippy::option_option)]
fn sed_address(s: &str) -> Option<Option<&str>> {
    let rest = match s.chars().next()? {
        '$' => &s[1..],
        '0'..='9' => s.trim_start_matches(|c: char| c.is_ascii_digit() || c == '~'),
        '+' => s[1..].trim_start_matches(|c: char| c.is_ascii_digit()),
        '/' => sed_pattern(&s[1..], '/')?,
        '\\' => return None,
        _ => return Some(None),
    };
    Some(Some(rest))
}

/// The text after a pattern and its `delimiter`. Programs disagree on a delimiter inside a
/// bracket expression, so there must be none.
fn sed_pattern(s: &str, delimiter: char) -> Option<&str> {
    let mut rest = s;
    loop {
        let c = rest.chars().next()?;
        rest = &rest[c.len_utf8()..];
        match c {
            _ if c == delimiter => return Some(rest),
            '\\' => {
                let mut escaped = rest.chars();
                escaped.next()?;
                rest = escaped.as_str();
            }
            '[' => {
                let end = bracket_end(rest)?;
                if rest[..end].contains(delimiter) {
                    return None;
                }
                rest = &rest[end..];
            }
            _ => {}
        }
    }
}

/// Where the bracket expression ends whose content starts `s`. A `]` in the first place is
/// literal, and `[:alpha:]` has its own.
fn bracket_end(s: &str) -> Option<usize> {
    let mut at = usize::from(s.starts_with('^'));
    at += usize::from(s[at..].starts_with(']'));
    loop {
        let rest = &s[at..];
        let c = rest.chars().next()?;
        if c == ']' {
            return Some(at + 1);
        }
        if rest.starts_with("[.") || rest.starts_with("[=") || rest.starts_with("\\]") {
            return None;
        }
        at += match rest.strip_prefix("[:") {
            Some(class) => class.find(":]")? + 4,
            None => c.len_utf8(),
        };
    }
}

/// The text after a replacement and its `delimiter`.
fn sed_until(s: &str, delimiter: char) -> Option<&str> {
    let mut escaped = false;
    for (i, c) in s.char_indices() {
        if escaped {
            escaped = false;
        } else if c == delimiter {
            return Some(&s[i + c.len_utf8()..]);
        } else {
            escaped = c == '\\';
        }
    }
    None
}

/// Options of the commands that show commits and differences.
const GIT_HISTORY: Options = Options {
    flags: "abcCDEFgimMpPqRsuwz",
    values: "GnS",
    apart: "",
    attached: "U",
    long: "abbrev-commit all author-date-order binary boundary branches cached cc check \
 cherry-pick color color-words count date-order decorate exit-code find-copies \
 find-renames first-parent follow full-history full-index function-context graph \
 histogram ignore-all-space ignore-blank-lines ignore-space-change left-right \
 merge-base merges minimal name-only name-status no-color no-commit-id \
 no-decorate no-ext-diff no-merges no-patch no-prefix no-renames no-textconv \
 no-walk numstat oneline patch patch-with-stat patience pickaxe-all pickaxe-regex \
 quiet raw relative remotes reverse root shortstat simplify-by-decoration staged \
 stat summary tags text topo-order word-diff",
    long_values: "abbrev after author before color committer date decorate diff-algorithm \
 diff-filter find-renames format grep max-count pretty since skip stat unified \
 until word-diff",
    number: true,
    first: false,
};

/// What `git` reads: `args` start with the command.
fn git(args: &[Arg]) -> Option<Files> {
    let [command, args @ ..] = args else {
        return None;
    };
    if command.glob {
        return None;
    }
    // It runs the signature program.
    let signature = |a: &Arg| {
        a.text.contains("signature")
            || ["%G", "%+G", "%-G", "% G"]
                .iter()
                .any(|g| a.text.contains(g))
    };
    if args.iter().any(signature) {
        return None;
    }
    let first = args.first().map(|a| a.text.as_str());
    let refs = |options: Options| {
        let parsed = options.parse(args)?;
        text(&parsed.operands).map(|_| parsed)
    };
    let (options, args, contents_below) = match command.text.as_str() {
        "--version" => return args.is_empty().then(Files::default),
        "diff" | "log" | "show" | "whatchanged" | "rev-list" | "diff-tree" => {
            (GIT_HISTORY, args, true)
        }
        "stash" if matches!(first, Some("list" | "show")) => (GIT_HISTORY, &args[1..], true),
        "reflog" => {
            let parsed = refs(GIT_HISTORY)?;
            // Other words are commands such as `expire`, or references.
            let show = parsed.operands.first().is_none_or(|a| a.text == "show");
            return show.then(|| Files {
                contents_below: true,
                ..files_or_here(&[])
            });
        }
        "status" => (
            Options {
                flags: "bsuvz",
                long: "branch ignored long porcelain short show-stash untracked-files verbose",
                long_values: "ignored porcelain untracked-files",
                ..Options::default()
            },
            args,
            false,
        ),
        "grep" => (
            Options {
                flags: "acEFGhHiIlLnopPqvwW",
                values: "ABCem",
                long: "all-match and break cached count extended-regexp files-with-matches \
 fixed-strings heading ignore-case line-number name-only not only-matching or \
 untracked word-regexp",
                long_values: "after-context before-context context max-count",
                number: true,
                ..Options::default()
            },
            args,
            true,
        ),
        "ls-files" => (
            Options {
                flags: "cdmostuz",
                long: "cached deleted error-unmatch exclude-standard full-name modified others stage \
 unmerged",
                ..Options::default()
            },
            args,
            false,
        ),
        "ls-tree" => (
            Options {
                flags: "dlrtz",
                long: "full-name full-tree long name-only name-status",
                ..Options::default()
            },
            args,
            false,
        ),
        "blame" => (
            Options {
                flags: "cCefklMnpstw",
                values: "L",
                long: "line-porcelain porcelain show-email show-name",
                long_values: "abbrev date",
                ..Options::default()
            },
            args,
            true,
        ),
        "cat-file" => (
            Options {
                flags: "epst",
                ..Options::default()
            },
            args,
            true,
        ),
        "rev-parse" => (
            Options {
                flags: "q",
                long: "abbrev-ref absolute-git-dir all git-common-dir git-dir is-inside-work-tree quiet \
 short show-prefix show-toplevel symbolic-full-name verify",
                long_values: "abbrev-ref short",
                ..Options::default()
            },
            args,
            false,
        ),
        "describe" | "merge-base" | "shortlog" | "show-ref" | "for-each-ref" | "check-ignore"
        | "count-objects" => (
            Options {
                flags: match command.text.as_str() {
                    "shortlog" => "cens",
                    "check-ignore" => "nqv",
                    "count-objects" => "vH",
                    "merge-base" => "a",
                    _ => "",
                },
                long: "all always dirty email exact-match fork-point heads is-ancestor long no-merges \
 numbered octopus summary tags verify",
                long_values: "abbrev contains count format match merged points-at since sort until",
                ..Options::default()
            },
            args,
            false,
        ),
        "branch" | "tag" => {
            let branch = command.text == "branch";
            let parsed = refs(Options {
                flags: if branch { "alrv" } else { "ln" },
                long: if branch {
                    "all contains list merged no-color no-merged remotes show-current verbose"
                } else {
                    "contains list merged no-merged"
                },
                long_values: "contains format merged no-merged points-at sort",
                ..Options::default()
            })?;
            // A bare name would create one.
            let lists = parsed.has(&["l", "list"]) || parsed.operands.is_empty();
            return lists.then(|| files_or_here(&[]));
        }
        "remote" => {
            let known = matches!((first, args.len()), (None | Some("-v"), 0..=1))
                || first == Some("get-url") && args.len() == 2 && !args[1].glob;
            return known.then(|| files_or_here(&[]));
        }
        "worktree" => {
            let porcelain = args.get(1).is_none_or(|a| a.text == "--porcelain");
            return (first == Some("list") && porcelain && args.len() <= 2)
                .then(|| files_or_here(&[]));
        }
        _ => return None,
    };
    let parsed = options.parse(args)?;
    let mut operands = parsed.operands.as_slice();
    if command.text == "grep" && !parsed.has(&["e"]) {
        // The pattern.
        let [pattern, rest @ ..] = operands else {
            return None;
        };
        if pattern.glob {
            return None;
        }
        operands = rest;
    }
    let mut files = files(operands);
    for operand in operands {
        // `:(top)a` and `:/a` are not where they seem to be.
        if operand.text.starts_with(':') {
            return None;
        }
        // `HEAD:a`
        let mut parts = operand.text.splitn(3, ':').skip(1);
        let path = parts.next().filter(|path| !path.is_empty());
        // A colon in the revision: `HEAD^{/a:b}:c`.
        if parts.next().is_some() {
            return None;
        }
        if let Some(path) = path {
            files.places.push(Place {
                home: false,
                text: path.to_owned(),
                glob: operand.glob,
            });
        }
    }
    files.places.push(Place::here());
    files.contents_below = contents_below || parsed.has(&["v", "verbose"]);
    Some(files.and(&parsed.separate))
}

#[cfg(test)]
mod tests {
    use super::command_reads;

    fn reads_only(command: &str) -> bool {
        command_reads(command).is_some()
    }

    /// The paths, with `*` before one that the shell expands and `/**` after one whose
    /// contents are read.
    fn paths(command: &str) -> Vec<String> {
        let mut paths: Vec<_> = command_reads(command)
            .unwrap_or_else(|| panic!("{command}"))
            .into_iter()
            .map(|r| {
                let (glob, below) = (
                    if r.glob { "*" } else { "" },
                    if r.contents_below { "/**" } else { "" },
                );
                format!("{glob}{}{below}", r.path)
            })
            .collect();
        paths.sort();
        paths
    }

    #[track_caller]
    fn all(expected: bool, commands: &[&str]) {
        let wrong: Vec<_> = commands
            .iter()
            .filter(|c| reads_only(c) != expected)
            .collect();
        assert!(wrong.is_empty(), "expected {expected}: {wrong:#?}");
    }

    #[test]
    fn everyday_inspection_only_reads() {
        all(
            true,
            &[
                "ls",
                "ls -la /srv/app 2>/dev/null | head -40",
                "pwd && ls -la && echo \"---\" && find . -maxdepth 3 -not -path '*/.git/*' | head -100",
                "cd /srv/app && git log --oneline -5 && git status --short",
                "cd app; git -C ../other --no-pager diff HEAD~1 -- src/*.rs | wc -l",
                "grep -rn --include='*.rs' \"fn main\" src || echo none",
                "grep -RIn --exclude-dir=.git -E 'a|b' . 2>&1 | sort -u | uniq -c | sort -rn",
                "grep -rn x --include=*.md --exclude-dir=t* | head",
                "grep -n -A40 -B3 'x' a.rs | grep -v y; grep -C 2 -m5 x *.md",
                "sed -n '1,220p' AGENTS.md",
                "sed -n -e '10,$p' -e '/^fn/p' a.rs",
                "sed 's/[[:space:]]*$//; s/[^],]*//' a",
                "git log --format='%h %s' | sed -E 's/^[0-9]+ //g; s|a|b|' | cut -d' ' -f1",
                "find . -type f \\( -name '*.a' -o -name '*.b' \\) -print0",
                "find src docs -name '*.md' -newer a -printf '%p\\n' | sort -k2 -t,",
                "cat \"$HOME/notes.txt\" ~/todo.md",
                "cat < input.txt > /dev/null",
                "cat x &>/dev/null",
                "(cd sub && ls) && { pwd; id; }",
                "ps -ef | grep -i node | grep -v grep; pgrep -af node; ps aux; ps -o pid,etime -p 1",
                "ps -ef --forest; ps auxww; ps -eo pid,args --sort=-rss",
                "git branch -a; git branch --list --contains abc; git tag --list 'v*'; git remote -v",
                "git branch --show-current; git branch -vv; git worktree list",
                "git stash list; git reflog -5; git rev-parse HEAD^{tree}; git show HEAD:a.rs",
                "git log -3 -S needle --since=yesterday --stat -- a b; git diff -U0 --cached",
                "git log --all --name-only --pretty=format:%h --grep='x'; git blame -L 1,20 a.rs",
                "git grep -n 'a::b' HEAD -- src; git grep -n x -- '*.rs'; git ls-files -s; git ls-tree -r --name-only HEAD",
                "git cat-file -p HEAD; git merge-base --is-ancestor a b",
                "set -euo pipefail\nls\n# done\nwc -l a",
                "timeout 20 rg -n 'x' src; rg --files -g '*.rs'; rg -tpy -A 3 x",
                "date -u +%FT%TZ; date -d yesterday; date +%s; command -v node; type ls",
                "jq -r '.a[] | .b' x.json | tr a b; jq -n --arg a b '$a'",
                "[ -f a ] && test -d b; printf '%s\\n' x",
                "! grep -q x a",
                "sleep 1; head -c 100 a; tail -n +3 b; tail -c200 c",
                "/usr/bin/stat a; stat -c %s a; du -sh a; df -h; file a; tree -L 2",
                "diff -u a b; sha256sum a; wc -lc *.rs; cat .hya/*",
            ],
        );
    }

    #[test]
    fn writing_running_and_network_commands_are_not_certified() {
        all(
            false,
            &[
                "",
                "rm a",
                "touch a",
                "ls && rm a",
                "ls | tee a",
                "ls > a",
                "ls >> a",
                "ls >| a",
                "ls &> a",
                "ls >& a",
                "ls <> a",
                "ls 2> err",
                "(ls) > a",
                "ls &",
                "curl https://example.com",
                "cat < /dev/tcp/example.com/80",
                "cat < /tmp/../dev/tcp/example.com/80",
                "gh pr view 1",
                "python3 -c 'print(1)'",
                "./ls",
                "/tmp/ls",
                "env",
                "printenv",
                "cargo test",
                "sudo ls",
                "ls() { rm a; }; ls",
                "alias ls=rm",
                "eval ls",
                "bash -c ls",
                "ls | xargs cat",
                "timeout 5 rm a",
                "timeout -s KILL 5 ls",
                "timeout 5 cd /srv",
                "timeout 5 timeout 5 git -C a log",
                "arch -arm64 touch a",
                "whereis -m '/dev/null;touch a;'",
            ],
        );
    }

    #[test]
    fn options_that_write_run_or_name_files_elsewhere_are_not_certified() {
        all(
            false,
            &[
                "sort -o a b",
                "sort -uo a b",
                "sort b -oa",
                "sort --output=a b",
                "sort --out a b",
                "sort --compress-program=./x b",
                "sort --files=a",
                "wc --file=a",
                "du --files0-from a",
                "uniq a b",
                "uniq -- a b",
                "uniq a*",
                "uniq - out",
                "uniq a -c",
                "uniq a --",
                "uniq -c a --",
                "tree -Lo 2 out",
                "tree -L2o out",
                "tree -Io x out",
                "shasum -a1c a",
                "shasum +c a",
                "shasum a +c",
                "cat a=~/x",
                "cat a=b:~/x",
                "find . -delete",
                "find . -exec rm {} +",
                "find . -execdir ./x \\;",
                "find . -ok rm {} \\;",
                "find . -fprintf a x",
                "find . -fprint a",
                "find . -fls a",
                "find -files0-from a",
                "find . -name *",
                "rg --pre ./x a",
                "rg --hostname-bin=./x a",
                "rg -z x a.gz",
                "rg -f a",
                "grep -f a b",
                "grep -hfa b",
                "tree -o a",
                "tree -L 1 -R -H . ",
                "file -C -m a",
                "file -bma b",
                "file -m ~/.netrc:x f",
                "file -f.env",
                "hexdump -vfa b",
                "strings @list",
                "shasum -c a",
                "sha256sum --check a",
                "diff --from-file=a b",
                "date -s 2020-01-01",
                "date --set=x",
                "date 010100002020",
                "date -f a",
                "sed -i s/a/b/ f",
                "sed -n -i.bak p f",
                "sed --in-place p f",
                "sed s/a/b/ f -i",
                "sed -n 'w out' f",
                "sed 's/a/b/w out' f",
                "sed 's/a/b/e' f",
                "sed '1e id' f",
                "sed 'e' f",
                "sed '1r /etc/passwd;w x' f",
                "sed 's/[/]/x/w out' f",
                "sed -n 's/[]/]/;/w ./p' f",
                "sed -n 's/[^]/]/;/w ./p' f",
                "sed -n 's/[[:alpha:]/]/;/w ./p' f",
                "sed 's/[]/]/;/e #/p' f",
                "sed 's/[\\]/]/w out' f",
                "sed 's/a/[/w out' f",
                "sed s,a,*, f",
                "sed -f script f",
                "sed 'p\nw out' f",
                "printf -v 'a[$(id)]' x",
                "printf '%n' PATH; ls",
                "printf 'a%-5ln' PATH",
                "printf a* PATH",
                "[ -v 'a[$(id)]' ]",
                "test -v 'a[$(id)]'",
                "jq -n env",
                "jq -n '$ENV.TOKEN'",
                "jq -n .,*",
                "jq -f script a",
                "jq . a --slurpfile b c",
                "jq -n 'import \"x\" as $d {search: \"~/a\"}; $d'",
                "ps auxe",
                "ps aux*",
                "ps e",
                "ps -p 1 e",
                "ps -E",
                "ps --forest e",
                "ps -auxe",
                "ps -axeww",
                "ps -ax -e",
                "ps -eTH -p 1",
                "ps -eT --forest",
                "ps -C -Eww",
                "ps -o -E",
                "grep --context 2 a",
                "head -n -c a",
                "cut -d -f a",
                "ps aux -e",
                "ps -o environ",
            ],
        );
    }

    #[test]
    fn git_commands_that_change_or_run_are_not_certified() {
        all(
            false,
            &[
                "git",
                "git push",
                "git fetch",
                "git checkout main",
                "git commit -m x",
                "git reset --hard",
                "git branch new",
                "git branch -r new",
                "git branch -D old",
                "git branch -m a b",
                "git branch --contains a new",
                "git branch a*",
                "git tag v1",
                "git tag -d v1",
                "git stash",
                "git stash drop",
                "git worktree add x",
                "git remote add a b",
                "git remote show origin",
                "git reflog expire --all",
                "git reflog delete HEAD@{1}",
                "git reflog expir* --all",
                "git config --list",
                "git -c core.pager=./x log",
                "git -c core.fsmonitor=./x status",
                "git --git-dir=x status",
                "git --exec-path=. status",
                "git -C a* log",
                "git lo*",
                "git diff --output=a",
                "git diff --outp a",
                "git diff -Oa",
                "git log --pretty --output=a --format=%s",
                "git log --format --output=a",
                "git diff --abbrev --output=a",
                "git diff --unified --output=a",
                "git diff -U --output=a",
                "git rev-list -L --output=a HEAD",
                "git shortlog --count --output=a HEAD",
                "git blame --abbrev --contents=a b",
                "git show --abbrev HEAD:a",
                "git log -L1,3:.env",
                "git show 'HEAD^{/a:b}:.env'",
                "git diff HEAD:a..HEAD:.env",
                "git diff --no-index a b",
                "git diff --no-ind a b",
                "git log --ext-diff -p",
                "git log --help",
                "git log --stdin",
                "git log --show-signature",
                "git log --format=%G?",
                "git log --format=%+GS",
                "git log --format=%-GK",
                "git for-each-ref --format='%(signature)'",
                "git grep -O./x a",
                "git grep -nO a",
                "git grep --open-files-in-pager=./x a",
                "git grep --no-index x",
                "git grep -f a",
                "git grep x -- ':(top).netrc'",
                "git blame --contents a b",
                "git blame -S a b",
                "git blame --ignore-revs-file a b",
                "git cat-file --textconv HEAD:a",
                "git cat-file --filters HEAD:a",
                "git cat-file --batch",
                "git cat-file --batch-c",
                "git archive HEAD",
                "git ls-remote origin",
            ],
        );
    }

    #[test]
    fn what_is_known_only_at_run_time_is_not_certified() {
        all(
            false,
            &[
                "$cmd",
                "ls $x",
                "ls \"$x\"",
                "ls $(rm a)",
                "ls `rm a`",
                "diff <(ls) <(rm a)",
                "ls ${x:=y}",
                "ls $((x))",
                "HOME=/x cat ~/a",
                "PATH=. ls",
                "x=1",
                "for f in a b; do ls $f; done",
                "if ls; then rm a; fi",
                "cat <<EOF\n$(rm a)\nEOF",
                "sort {-o,a} b",
                "sort -{o,u} b",
                "sort -* b",
                "l\\s",
                "'rm' a",
                "$'\\x72m' a",
                "coproc ls",
                "ls 'unterminated",
                // The shell splits these into words.
                "cat $HOME/a",
                "cat $PWD/a",
                "cat \"$HOME.old/a\"",
                "cat ~root/a",
                // Only the shell knows where these lead.
                "cd -",
                "cd ..",
                "cd a/../b && ls",
                "cd a*",
                "cd ?P && cat a",
                "cd '' && cat a",
                "git -C '' status",
            ],
        );
    }

    #[test]
    fn paths_are_what_the_program_opens() {
        for (command, expected) in [
            ("cat ~/.ssh/config", vec!["~/.ssh/config"]),
            ("cat \"$HOME/.ssh/config\"", vec!["~/.ssh/config"]),
            ("cat '~/c' ~", vec!["./~/c", "~"]),
            ("cat ~/.s*/id", vec!["*~/.s*/id"]),
            ("cat 's*' -n", vec!["-n", "s*"]),
            ("cat -- --x/../a", vec!["--x/../a"]),
            ("cat < .env", vec![".env"]),
            ("cat a | head -", vec!["-", "a"]),
            ("echo ~/.ssh; printf .env; cat <<< .env", vec![]),
            ("grep -rn token src", vec!["src/**"]),
            ("grep -rn token", vec!["./**"]),
            ("grep -rne token src", vec!["src/**", "token/**"]),
            ("grep .env a -r", vec!["-r/**", "a/**"]),
            ("grep x a ~/b", vec!["a", "~/b"]),
            ("ps -ef | grep .env", vec![]),
            ("rg x", vec!["./**"]),
            ("diff a b", vec!["a/**", "b/**"]),
            ("sed -n 5p a", vec!["a"]),
            // BSD stops at the first operand, so the rest are files.
            ("head a -n ~/b", vec!["-n", "a", "~/b"]),
            ("cut -c1-9 a -d ~/b", vec!["-d", "a", "~/b"]),
            ("head -n5 a", vec!["a"]),
            ("ls; find -name .env", vec!["."]),
            ("find a b -newer c", vec!["a", "b", "c"]),
            ("git show HEAD:a", vec!["./**", "HEAD:a/**", "a/**"]),
            ("git status a", vec![".", "a"]),
            ("git status -v", vec!["./**"]),
            ("git stash list -p", vec!["./**"]),
            ("git reflog -p", vec!["./**"]),
            (
                "cd ~/.config && cat hya/a",
                vec!["~/.config", "~/.config/hya/a"],
            ),
            ("cd ~/.ssh && ls", vec!["~/.ssh"]),
            ("cd / && cat a", vec!["/", "/a"]),
            ("cd a; cat b", vec!["a", "a/b", "b"]),
            ("cd a || cat b", vec!["a", "b"]),
            ("cd a && cat b || cat c", vec!["a", "a/b", "a/c", "c"]),
            ("! cd a && cat b", vec!["a", "a/b", "b"]),
            (
                "cd a && cd b && cat c; cat d",
                vec!["a", "a/b", "a/b/c", "a/b/d", "a/d", "d"],
            ),
            ("cd a | cat b", vec!["a", "b"]),
            ("{ cd a; } && cat b", vec!["a", "a/b", "b"]),
            ("cd; cat a", vec!["a", "~", "~/a"]),
            ("cd '~' && cat ../a", vec!["./~", "./~/../a"]),
            ("cd ~ && cat ~/a ./b", vec!["~", "~/./b", "~/a"]),
            ("git -C a -C b ls-files c", vec!["a/b", "a/b/c"]),
            ("timeout 5 git -C a log -C b", vec!["a/**", "a/b/**"]),
        ] {
            let mut expected = expected;
            expected.sort_unstable();
            assert_eq!(paths(command), expected, "{command}");
        }
        let many: String = (0..600).map(|i| format!(" a{i}")).collect();
        let many = format!("cat{many}");
        assert!(!reads_only(&many));
    }
}
