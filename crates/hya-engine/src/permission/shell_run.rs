//! What a simple command runs and writes, beyond its own words: the program behind a path or
//! a wrapper (`/bin/rm`, `env rm`), a script written out in an argument (`bash -c '...'`),
//! and the operands that common programs write.
//!
//! Only `deny` and `ask` rules and file denies read this, so a wrong reading can make them
//! stricter but can never widen an `allow` rule. The option tables cover GNU and BSD; an
//! option that is not listed counts as one without a separate value.

use std::collections::BTreeSet;

/// An argument of a command.
pub(super) struct Word {
    /// The value of a literal word, otherwise its source text.
    pub(super) text: String,
    pub(super) literal: bool,
}

/// What a command runs in turn.
pub(super) enum Runs<'a> {
    Command(&'a [Word]),
    Script(String),
}

/// Which options of a program take a value.
#[derive(Clone, Copy)]
struct Options {
    /// Short options whose value is the rest of the word or else the next word.
    value: &'static str,
    /// Short options whose value is the rest of the word, if any.
    attached: &'static str,
    /// Long options whose value may be the next word.
    long: &'static [&'static str],
}

const NONE: Options = Options {
    value: "",
    attached: "",
    long: &[],
};

struct Opt<'a> {
    /// `--name`, or a group of short options up to the one that takes the value.
    name: &'a str,
    value: Option<&'a str>,
    /// Words read, the value included.
    len: usize,
}

impl Opt<'_> {
    /// Whether this is the option `short`, alone or in a group, or `long`.
    fn is(&self, short: char, long: &str) -> bool {
        if self.name.starts_with("--") {
            self.name == long
        } else {
            self.name.contains(short)
        }
    }
}

/// The program that a command name stands for: `rm` for `/bin/rm` and `./rm`.
pub(super) fn program_name(text: &str) -> &str {
    match text.rsplit_once('/') {
        Some((_, name)) if !name.is_empty() => name,
        _ => text,
    }
}

impl Options {
    /// The option at the start of `args`, or `None` at an operand or `--`.
    fn read<'a>(self, args: &'a [Word]) -> Option<Opt<'a>> {
        let word = args.first()?.text.as_str();
        if !word.starts_with('-') || word == "-" || word == "--" {
            return None;
        }
        let next = || args.get(1).map(|w| w.text.as_str());
        if word.starts_with("--") {
            if let Some((name, value)) = word.split_once('=') {
                return Some(Opt {
                    name,
                    value: Some(value),
                    len: 1,
                });
            }
            let takes = self.long.contains(&word);
            return Some(Opt {
                name: word,
                value: next().filter(|_| takes),
                len: 1 + usize::from(takes),
            });
        }
        for (i, c) in word.char_indices().skip(1) {
            let (name, rest) = word.split_at(i + c.len_utf8());
            if self.attached.contains(c) {
                let value = Some(rest);
                return Some(Opt {
                    name,
                    value,
                    len: 1,
                });
            }
            if self.value.contains(c) {
                let separate = rest.is_empty();
                return Some(Opt {
                    name,
                    value: if separate { next() } else { Some(rest) },
                    len: 1 + usize::from(separate),
                });
            }
        }
        Some(Opt {
            name: word,
            value: None,
            len: 1,
        })
    }

    /// The options before the first operand, and everything after them.
    fn leading<'a>(self, mut args: &'a [Word]) -> (Vec<Opt<'a>>, &'a [Word]) {
        let mut found = Vec::new();
        while let Some(option) = self.read(args) {
            args = args.get(option.len..).unwrap_or_default();
            found.push(option);
        }
        (found, after_options(args))
    }

    /// All options and operands; options may follow operands.
    fn all<'a>(self, mut args: &'a [Word]) -> (Vec<Opt<'a>>, Vec<&'a Word>) {
        let (mut found, mut operands) = (Vec::new(), Vec::new());
        while let Some(word) = args.first() {
            if word.text == "--" {
                operands.extend(&args[1..]);
                break;
            }
            let len = if let Some(option) = self.read(args) {
                let len = option.len;
                found.push(option);
                len
            } else {
                operands.push(word);
                1
            };
            args = args.get(len..).unwrap_or_default();
        }
        (found, operands)
    }
}

/// `args` without a `--` that ends the options.
fn after_options(args: &[Word]) -> &[Word] {
    match args {
        [first, rest @ ..] if first.text == "--" => rest,
        _ => args,
    }
}

/// `A=1 B=2` before the command of `env` and `sudo`.
fn after_assignments(args: &[Word]) -> &[Word] {
    let count = args.iter().take_while(|w| {
        w.text
            .split_once('=')
            .is_some_and(|(name, _)| !name.is_empty() && !name.contains('/'))
    });
    &args[count.count()..]
}

fn joined(args: &[Word]) -> String {
    let words: Vec<&str> = args.iter().map(|w| w.text.as_str()).collect();
    words.join(" ")
}

/// The command or script that the program `name` runs, when `args` spell it out.
pub(super) fn runs<'a>(name: &str, args: &'a [Word]) -> Option<Runs<'a>> {
    let command = |options: Options| options.leading(args).1;
    let rest = match name {
        "bash" | "sh" | "zsh" | "dash" | "ksh" => return shell_script(args).map(Runs::Script),
        "eval" => {
            let args = after_options(args);
            return args
                .iter()
                .all(|w| w.literal)
                .then(|| Runs::Script(joined(args)));
        }
        "command" => {
            let (options, rest) = NONE.leading(args);
            // `-v` and `-V` only describe the command.
            if options.iter().any(|o| o.name.contains(['v', 'V'])) {
                return None;
            }
            rest
        }
        "builtin" | "nohup" | "setsid" => command(NONE),
        "busybox" => args,
        "exec" => command(Options { value: "a", ..NONE }),
        "time" => command(Options {
            value: "fo",
            long: &["--format", "--output"],
            ..NONE
        }),
        "nice" => command(Options {
            value: "n",
            long: &["--adjustment"],
            ..NONE
        }),
        "stdbuf" => command(Options {
            value: "ioe",
            long: &["--input", "--output", "--error"],
            ..NONE
        }),
        "timeout" => command(Options {
            value: "ks",
            long: &["--kill-after", "--signal"],
            ..NONE
        })
        .get(1..)?,
        "sudo" => after_assignments(command(Options {
            value: "acCDghpRrtTuU",
            long: &[
                "--auth-type",
                "--chdir",
                "--chroot",
                "--close-from",
                "--command-timeout",
                "--group",
                "--host",
                "--login-class",
                "--other-user",
                "--prompt",
                "--role",
                "--type",
                "--user",
            ],
            ..NONE
        })),
        "doas" => command(Options {
            value: "aCu",
            ..NONE
        }),
        "xargs" => command(Options {
            value: "adEIJLnPRsS",
            attached: "eil",
            long: &[
                "--arg-file",
                "--delimiter",
                "--max-args",
                "--max-chars",
                "--max-procs",
                "--process-slot-var",
            ],
        }),
        "env" => {
            let env = Options {
                value: "aCPSu",
                long: &["--argv0", "--chdir", "--split-string", "--unset"],
                ..NONE
            };
            let (mut options, mut rest) = env.leading(args);
            // A lone `-` is `-i`. BSD takes more options after it.
            while let [dash, more @ ..] = rest
                && dash.text == "-"
            {
                let (found, after) = env.leading(more);
                options.extend(found);
                rest = after;
            }
            let split = options.iter().find(|o| o.is('S', "--split-string"));
            if let Some(script) = split.and_then(|o| o.value) {
                // `env` splits the text into its own arguments.
                return Some(Runs::Script(format!("env {script} {}", joined(rest))));
            }
            after_assignments(rest)
        }
        _ => return None,
    };
    (!rest.is_empty()).then_some(Runs::Command(rest))
}

/// The name of a long option of a shell. Bash also takes its own with one dash.
fn long_shell_option(word: &str) -> Option<&str> {
    word.strip_prefix("--").or_else(|| {
        word.strip_prefix('-').filter(|name| {
            matches!(
                *name,
                "debug"
                    | "debugger"
                    | "dump-po-strings"
                    | "dump-strings"
                    | "help"
                    | "init-file"
                    | "login"
                    | "noediting"
                    | "noprofile"
                    | "norc"
                    | "posix"
                    | "pretty-print"
                    | "rcfile"
                    | "restricted"
                    | "verbose"
                    | "version"
            )
        })
    })
}

/// The script of `sh -c script`, when it is literal text.
fn shell_script(mut args: &[Word]) -> Option<String> {
    let mut script = false;
    while let Some(word) = args.first().map(|w| w.text.as_str()) {
        let mut len = 1;
        if matches!(word, "-" | "--") {
            args = &args[1..];
            break;
        } else if let Some(name) = long_shell_option(word) {
            len += usize::from(matches!(name, "rcfile" | "init-file"));
        } else if word.len() > 1 && word.starts_with(['-', '+']) {
            script |= word.starts_with('-') && word.contains('c');
            // Each `o` and `O` in a group takes one of the words after it.
            len += word.matches(['o', 'O']).count();
        } else {
            break;
        }
        args = args.get(len..)?;
    }
    args.first()
        .filter(|w| script && w.literal)
        .map(|w| w.text.clone())
}

/// Files that a program puts into `directory` under their own names, as `cp a b dir` does.
#[derive(Clone, Debug)]
pub(super) struct Placed {
    pub(super) directory: String,
    /// The command reads `directory` as one. Otherwise it is a file unless it exists as one.
    pub(super) certain: bool,
    pub(super) names: BTreeSet<String>,
}

/// The operands of the program `name` that it writes.
pub(super) fn written<'a>(name: &str, args: &'a [Word]) -> (Vec<&'a str>, Option<Placed>) {
    let literal = |words: Vec<&'a Word>| {
        let words = words.into_iter().filter(|w| w.literal);
        words.map(|w| w.text.as_str()).collect::<Vec<_>>()
    };
    let options = match name {
        "dd" => {
            let files = literal(args.iter().collect()).into_iter();
            return (files.filter_map(|w| w.strip_prefix("of=")).collect(), None);
        }
        "tee" => NONE,
        "truncate" => Options {
            value: "rs",
            long: &["--reference", "--size"],
            ..NONE
        },
        "sed" => Options {
            value: "ef",
            attached: "iI",
            long: &["--expression", "--file", "--line-length"],
        },
        "mv" | "cp" | "ln" => Options {
            value: "St",
            long: &["--suffix", "--target-directory"],
            ..NONE
        },
        "install" => Options {
            value: "BfghlmMNoSt",
            long: &[
                "--group",
                "--mode",
                "--owner",
                "--strip-program",
                "--suffix",
                "--target-directory",
            ],
            ..NONE
        },
        _ => return (Vec::new(), None),
    };
    let (options, mut operands) = options.all(args);
    let has = |short, long| options.iter().any(|o| o.is(short, long));
    let copies = matches!(name, "mv" | "cp" | "ln" | "install");
    if !copies || (name == "install" && has('d', "--directory")) {
        if name == "sed" {
            if !has('i', "--in-place") && !has('I', "--in-place") {
                return (Vec::new(), None);
            }
            // BSD takes the suffix as a word of its own, often `''`.
            operands.retain(|w| !w.text.is_empty());
            if !has('e', "--expression") && !has('f', "--file") && !operands.is_empty() {
                operands.remove(0);
            }
        }
        return (literal(operands), None);
    }
    let directory = options
        .iter()
        .find(|o| o.is('t', "--target-directory"))
        .and_then(|o| o.value);
    let target = match directory {
        Some(directory) => directory,
        // `ln file` makes a link in the current directory.
        None if name == "ln" && operands.len() == 1 => ".",
        None => match operands.pop() {
            Some(target) if target.literal => target.text.as_str(),
            _ => return (Vec::new(), None),
        },
    };
    let placed = Placed {
        directory: target.to_owned(),
        certain: directory.is_some()
            || operands.len() > 1
            || matches!(program_name(target), "." | ".." | "~")
            || target.ends_with('/'),
        names: literal(operands)
            .into_iter()
            .map(|source| program_name(source.trim_end_matches('/')))
            .filter(|file| !matches!(*file, "" | "." | ".."))
            .map(str::to_owned)
            .collect(),
    };
    (vec![target], Some(placed))
}
