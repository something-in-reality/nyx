//! What shows that each option does something. A unit test compares the names with those of the program, and the test
//! `options` runs the calls.

/// What shows that an option does something.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Shown {
    /// A call has another result with these arguments than without them. In both, `FILE` is a store path, and `DRV` a
    /// derivation that is not built.
    By(&'static str, &'static str),
    /// This test.
    In(&'static str),
    /// It does nothing, for this reason.
    Not(&'static str),
}

use Shown::{By, In, Not};

/// The commands with the options of an evaluation: how a call starts, and how it ends after the installable.
const EVALUATING: &[(&str, &str, &str)] = &[
    ("nix build", "build --dry-run", ""),
    ("nix copy", "copy --derivation --to ../to", ""),
    ("nix derivation show", "derivation show", ""),
    ("nix develop", "develop", "-c printenv name"),
    ("nix eval", "eval --apply '(it: it.name)'", ""),
    ("nix log", "log", ""),
    ("nix path-info", "path-info --derivation", ""),
    ("nix print-dev-env", "print-dev-env", ""),
    ("nix run", "run", ""),
    ("nix shell", "shell", "-c printenv PATH"),
];

/// For each command of [`EVALUATING`], where `CALL` and `END` are its parts. Each installable is another derivation.
const OF_EVALUATIONS: &[(&str, Shown)] = &[
    ("--impure", By("CALL .#impure END", "--impure")),
    ("--override-input", By("CALL .#of-input END", "--override-input input path:../other")),
    ("--inputs-from", By("CALL input#drv END", "--inputs-from .")),
    ("--no-write-lock-file", By("CALL .#of-input END", "--no-write-lock-file")),
    (
        "--expr",
        By(
            "CALL drv END",
            "--expr '{ drv = derivation { name = \"of-expression\"; system = \"a\"; builder = \"/bin/bash\"; }; }'",
        ),
    ),
    ("--file", By("CALL drv END", "--file ./file.nix")),
    ("--arg", By("CALL drv --file ./function.nix END", "--arg number 2")),
    ("--argstr", By("CALL drv --file ./function.nix END", "--argstr text a")),
];

/// The commands of flakes.
const OF_FLAKES: &[(&str, &str)] = &[
    ("nix flake archive", "flake archive --json"),
    ("nix flake check", "flake check --no-build"),
    ("nix flake lock", "flake lock"),
    ("nix flake metadata", "flake metadata"),
    ("nix flake show", "flake show"),
];

/// For each command of [`OF_FLAKES`].
const OF_ONE_FLAKE: &[(&str, Shown)] = &[
    ("--override-input", By("CALL", "--override-input input path:../other")),
    ("--inputs-from", By("CALL input", "--inputs-from .")),
    ("--no-write-lock-file", By("CALL", "--no-write-lock-file")),
];

const INPUTS_ONLY: &str =
    "it allows an evaluation more, and this command evaluates the inputs only";

/// The options that all commands of a program have.
const GLOBAL: &[(&str, Shown)] = &[
    ("--store", In("older_programs_are_those_of_nix")),
    ("--print-build-logs", By("build .#failing", "--print-build-logs")),
    ("--log-format", By("build .#failing", "--log-format bar-with-logs")),
    ("--option", By("config show", "--option max-jobs 7")),
    ("--offline", By("config show", "--offline")),
    ("--show-trace", Not("it says how much is printed")),
    ("--quiet", Not("it says how much is printed")),
    ("--verbose", Not("it says how much is printed")),
    ("--no-eval-cache", Not("no results of evaluations are kept")),
];

/// The programs, of which each has the options of [`GLOBAL`].
const PROGRAMS: [&str; 5] = ["nix", "nix-store", "nix-env", "nix-collect-garbage", "nix-daemon"];

const OTHERS: &[(&str, &[(&str, Shown)])] = &[
    (
        "nix",
        &[
            ("--eval-store", In("builds_on_another_machine")),
            ("--refresh", In("sources_are_remembered")),
        ],
    ),
    (
        "nix build",
        &[
            ("--no-link", By("build FILE", "--no-link")),
            ("--out-link", By("build FILE", "--out-link other")),
            ("--print-out-paths", By("build FILE", "--print-out-paths")),
            ("--json", By("build FILE", "--json")),
            ("--dry-run", By("build DRV^*", "--dry-run")),
            ("--profile", By("build FILE", "--profile profile")),
        ],
    ),
    (
        "nix copy",
        &[
            ("--from", By("copy --to ../to OTHER", "--from ../full")),
            ("--to", By("copy --from ../full OTHER", "--to ../to")),
            ("--derivation", By("copy --to ../to DRV^*", "--derivation")),
            ("--no-check-sigs", In("builds_on_another_machine")),
            ("--substitute-on-destination", In("caches_of_the_other_store")),
        ],
    ),
    (
        "nix daemon",
        &[("--stdio", In("listener")), ("--max-connections", In("connections_of_a_user"))],
    ),
    ("nix derivation show", &[("--recursive", By("derivation show .#needing", "--recursive"))]),
    (
        "nix develop",
        &[
            ("--command", In("output_is_that_of_nix")),
            ("--profile", By("develop .#drv -c true", "--profile profile")),
        ],
    ),
    (
        "nix eval",
        &[
            ("--apply", By("eval .#text", "--apply x:x+x")),
            ("--json", By("eval .#set", "--json")),
            ("--raw", By("eval .#text", "--raw")),
        ],
    ),
    (
        "nix flake archive",
        &[("--impure", Not(INPUTS_ONLY)), ("--json", By("flake archive", "--json"))],
    ),
    (
        "nix flake check",
        &[
            ("--impure", By("flake check --no-build ../impure", "--impure")),
            ("--no-build", By("flake check", "--no-build")),
            ("--all-systems", By("flake check", "--all-systems")),
        ],
    ),
    ("nix flake lock", &[("--impure", Not(INPUTS_ONLY))]),
    (
        "nix flake metadata",
        &[("--impure", Not(INPUTS_ONLY)), ("--json", By("flake metadata", "--json"))],
    ),
    (
        "nix flake prefetch",
        &[
            ("--json", By("flake prefetch path:../other", "--json")),
            ("--out-link", By("flake prefetch path:../other", "--out-link link")),
        ],
    ),
    (
        "nix flake show",
        &[
            ("--impure", By("flake show ../impure", "--impure")),
            ("--json", By("flake show", "--json")),
            ("--all-systems", By("flake show", "--all-systems")),
        ],
    ),
    ("nix flake update", &[("--flake", By("flake update", "--flake ../other"))]),
    (
        "nix hash convert",
        &[
            ("--hash-algo", By("hash convert HASH", "--hash-algo sha256")),
            ("--to", By("hash convert sha256-HASH", "--to base16")),
        ],
    ),
    (
        "nix path-info",
        &[
            ("--all", By("path-info", "--all")),
            ("--recursive", By("path-info --derivation .#needing", "--recursive")),
            ("--derivation", By("path-info .#drv", "--derivation")),
            ("--size", By("path-info FILE", "--size")),
            ("--closure-size", By("path-info FILE", "--closure-size")),
            ("--human-readable", By("path-info --size FILE", "--human-readable")),
            ("--help", By("path-info FILE", "--help")),
            ("--sigs", By("path-info FILE", "--sigs")),
            ("--json", By("path-info FILE", "--json")),
            ("--json-format", By("path-info --json FILE", "--json-format 2")),
        ],
    ),
    ("nix print-dev-env", &[("--profile", By("print-dev-env .#drv", "--profile profile"))]),
    ("nix shell", &[("--command", In("output_is_that_of_nix"))]),
    ("nix store gc", &[("--max", In("older_programs_change_the_store"))]),
    (
        "nix-store",
        &[
            ("--query", In("older_programs_are_those_of_nix")),
            ("--realise", In("older_programs_are_those_of_nix")),
            ("--delete", In("older_programs_change_the_store")),
            ("--gc", In("older_programs_change_the_store")),
            ("--export", In("older_programs_are_those_of_nix")),
            ("--import", In("older_programs_change_the_store")),
            ("--load-db", In("older_programs_change_the_store")),
            ("--check-validity", In("older_programs_are_those_of_nix")),
            ("--references", In("older_programs_are_those_of_nix")),
            ("--requisites", In("older_programs_are_those_of_nix")),
            ("--referrers", In("older_programs_are_those_of_nix")),
            ("--deriver", In("older_programs_are_those_of_nix")),
            ("--outputs", In("older_programs_are_those_of_nix")),
            ("--roots", In("older_programs_are_those_of_nix")),
            ("--hash", In("older_programs_are_those_of_nix")),
            ("--print-roots", In("older_programs_change_the_store")),
            ("--print-live", In("older_programs_change_the_store")),
            ("--print-dead", In("older_programs_are_those_of_nix")),
        ],
    ),
    (
        "nix-env",
        &[
            ("--profile", In("older_programs_are_those_of_nix")),
            ("--set", In("older_programs_are_those_of_nix")),
            ("--list-generations", In("older_programs_are_those_of_nix")),
        ],
    ),
    ("nix-collect-garbage", &[("--delete-older-than", In("older_programs_change_the_store"))]),
    ("nix-daemon", &[("--stdio", In("answers_arrive_at_once"))]),
];

/// An option of a command.
pub(crate) struct Row {
    pub(crate) command: String,
    pub(crate) option: &'static str,
    pub(crate) shown: Shown,
    /// The call of [`Shown::By`] without the option.
    pub(crate) call: String,
}

fn rows(
    command: &str,
    options: &[(&'static str, Shown)],
    call: &dyn Fn(&str) -> String,
) -> Vec<Row> {
    let row = |(option, shown): &(&'static str, Shown)| {
        let call = if let By(base, _) = shown { call(base) } else { String::new() };
        Row { command: command.to_owned(), option, shown: *shown, call }
    };
    options.iter().map(row).collect()
}

/// All options of all commands.
pub(crate) fn all() -> Vec<Row> {
    let mut all = Vec::new();
    for program in PROGRAMS {
        all.append(&mut rows(program, GLOBAL, &str::to_owned));
    }
    for (command, start, end) in EVALUATING {
        let call = |base: &str| base.replace("CALL", start).replace("END", end).trim().to_owned();
        all.append(&mut rows(command, OF_EVALUATIONS, &call));
    }
    for (command, start) in OF_FLAKES {
        all.append(&mut rows(command, OF_ONE_FLAKE, &|base| base.replace("CALL", start)));
    }
    for (command, options) in OTHERS {
        all.append(&mut rows(command, options, &str::to_owned));
    }
    all
}
