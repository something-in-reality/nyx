//! What shows that each option does something. A unit test compares the names with those of the program, and the test
//! `options` runs the calls.

/// What shows that an option does something: a call, what is added to it, and a text. A call that newly fails shows nothing,
/// unless it is said. In calls, `FILE` is a store path, `DRV` a derivation that
/// is not built, `FAILING` one that fails, and `OTHER` a path of the store `../full` only.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Shown {
    /// The call prints the text with the option only.
    By(&'static str, &'static str, &'static str),
    /// The call prints the text without the option only.
    Without(&'static str, &'static str, &'static str),
    /// With the option only, a file has a name with the text, or it is in the lock file.
    Writes(&'static str, &'static str, &'static str),
    /// Without the option only, a file has a name with the text.
    Omits(&'static str, &'static str, &'static str),
    /// The call fails with the option only, and says this.
    Fails(&'static str, &'static str, &'static str),
    /// The call succeeds with the option only.
    Works(&'static str, &'static str),
    /// This test.
    In(&'static str),
    /// It does nothing, for this reason.
    Not(&'static str),
}

use Shown::{By, Fails, In, Not, Omits, Without, Works, Writes};

/// The commands with the options of an evaluation: how a call starts, and how it ends after the installable.
const EVALUATING: &[(&str, &str, &str)] = &[
    ("nix build", "nix build --dry-run", ""),
    ("nix copy", "nix copy --derivation --to ../to", ""),
    ("nix derivation show", "nix derivation show", ""),
    ("nix develop", "nix develop", "-c printenv name"),
    ("nix eval", "nix eval --apply '(it: it.name)'", ""),
    ("nix log", "nix log", ""),
    ("nix path-info", "nix path-info --derivation", ""),
    ("nix print-dev-env", "nix print-dev-env", ""),
    ("nix run", "nix run", ""),
    ("nix shell", "nix shell", "-c printenv PATH"),
];

/// For each command of [`EVALUATING`], where `CALL` and `END` are its parts. Each option leads to another derivation.
const OF_EVALUATIONS: &[(&str, Shown)] = &[
    ("--impure", By("CALL .#impure END", "--impure", "impure-yes")),
    (
        "--override-input",
        By("CALL .#of-input END", "--override-input input path:../other", "of-input-2"),
    ),
    ("--inputs-from", By("CALL input#drv END", "--inputs-from .", "drv-of-input-1")),
    (
        "--no-write-lock-file",
        Omits("CALL .#of-input END", "--no-write-lock-file", "flake/flake.lock "),
    ),
    ("--expr", By("CALL drv END", "--expr EXPRESSION", "of-expression")),
    ("--file", By("CALL drv END", "--file ./file.nix", "of-file")),
    ("--arg", By("CALL drv --file ./function.nix END", "--arg number 2", "f-2-b")),
    ("--argstr", By("CALL drv --file ./function.nix END", "--argstr text a", "f-1-a")),
];

/// The commands of flakes.
const OF_FLAKES: &[(&str, &str)] = &[
    ("nix flake archive", "nix flake archive --json"),
    ("nix flake check", "nix flake check --no-build"),
    ("nix flake lock", "nix flake lock"),
    ("nix flake metadata", "nix flake metadata"),
    ("nix flake show", "nix flake show"),
];

/// For each command of [`OF_FLAKES`].
const OF_ONE_FLAKE: &[(&str, Shown)] = &[
    ("--inputs-from", Works("CALL input", "--inputs-from .")),
    ("--no-write-lock-file", Omits("CALL", "--no-write-lock-file", "flake/flake.lock ")),
];

const INPUTS_ONLY: &str =
    "it allows an evaluation more, and this command evaluates the inputs only";
const PRINTS_LESS: &str = "it says how much is printed";
const KEEPS_NOTHING: &str = "no results of evaluations are kept";
const BUILDS_NOTHING: &str = "nothing is built or copied";

const LOGS: &str = "failing> a line";
const OVERRIDE: &str = "--override-input input path:../other";

/// The options that all commands of a program have, for each program.
const GLOBAL: &[(&str, &[(&str, Shown)])] = &[
    (
        "nix",
        &[
            ("--store", In("older_programs_are_those_of_nix")),
            ("--eval-store", In("builds_on_another_machine")),
            ("--refresh", In("a_lock_file_gets_the_present_source")),
            ("--print-build-logs", By("nix build .#failing", "--print-build-logs", LOGS)),
            ("--log-format", By("nix build .#failing", "--log-format bar-with-logs", LOGS)),
            ("--option", By("nix config show", "--option max-jobs 7", "max-jobs = 7")),
            ("--offline", In("caches_of_the_other_store")),
            ("--show-trace", Not(PRINTS_LESS)),
            ("--quiet", Not(PRINTS_LESS)),
            ("--verbose", Not(PRINTS_LESS)),
            ("--no-eval-cache", Not(KEEPS_NOTHING)),
        ],
    ),
    (
        "nix-store",
        &[
            ("--store", In("older_programs_are_those_of_nix")),
            ("--print-build-logs", By("nix-store -r FAILING", "--print-build-logs", LOGS)),
            ("--log-format", By("nix-store -r FAILING", "--log-format raw-with-logs", LOGS)),
            ("--option", By("nix-store -r FAILING", "--option log-lines 1", "Last 1 log lines")),
            ("--offline", In("caches_of_the_other_store")),
            ("--show-trace", Not(PRINTS_LESS)),
            ("--quiet", Not(PRINTS_LESS)),
            ("--verbose", Not(PRINTS_LESS)),
            ("--no-eval-cache", Not(KEEPS_NOTHING)),
        ],
    ),
    (
        "nix-env",
        &[
            ("--store", In("older_programs_are_those_of_nix")),
            (
                "--print-build-logs",
                By("nix-env -p profile --set FAILING", "--print-build-logs", LOGS),
            ),
            (
                "--log-format",
                By("nix-env -p profile --set FAILING", "--log-format multiline-with-logs", LOGS),
            ),
            (
                "--option",
                By("nix-env -p profile --set FAILING", "--option log-lines 1", "Last 1 log lines"),
            ),
            ("--offline", In("caches_of_the_other_store")),
            ("--show-trace", Not(PRINTS_LESS)),
            ("--quiet", Not(PRINTS_LESS)),
            ("--verbose", Not(PRINTS_LESS)),
            ("--no-eval-cache", Not(KEEPS_NOTHING)),
        ],
    ),
    (
        "nix-collect-garbage",
        &[
            ("--store", In("older_programs_change_the_store")),
            ("--print-build-logs", Not(BUILDS_NOTHING)),
            ("--log-format", Not(BUILDS_NOTHING)),
            (
                "--option",
                Fails(
                    "nix-collect-garbage --store ../to",
                    "--option min-free x",
                    "a number of bytes",
                ),
            ),
            ("--offline", Not(BUILDS_NOTHING)),
            ("--show-trace", Not(PRINTS_LESS)),
            ("--quiet", Not(PRINTS_LESS)),
            ("--verbose", Not(PRINTS_LESS)),
            ("--no-eval-cache", Not(KEEPS_NOTHING)),
        ],
    ),
    (
        "nix-daemon",
        &[
            ("--store", In("access_tokens_stay_here")),
            ("--print-build-logs", Not("its client prints them")),
            ("--log-format", Not("its client prints them")),
            // Without a client, it ends with another error.
            (
                "--option",
                By("nix-daemon --stdio --store ../to", "--option min-free x", "a number of bytes"),
            ),
            ("--offline", In("caches_of_the_other_store")),
            ("--show-trace", Not(PRINTS_LESS)),
            ("--quiet", Not(PRINTS_LESS)),
            ("--verbose", Not(PRINTS_LESS)),
            ("--no-eval-cache", Not(KEEPS_NOTHING)),
        ],
    ),
];

/// The settings, of which each is an option of all commands.
const SETTINGS: &[(&str, Shown)] = &[
    ("access-tokens", In("a_token_is_for_one_machine")),
    ("allowed-users", Fails("nix config show", "--allowed-users a", "has to be '*'")),
    ("auto-optimise-store", Fails("nix config show", "--auto-optimise-store", "has to be 'false'")),
    ("builders", Fails("nix config show", "--builders ssh://a", "has to be ''")),
    ("build-users-group", Fails("nix config show", "--build-users-group a", "has to be 'nixbld'")),
    ("connect-timeout", By("nix config show", "--connect-timeout 7", "connect-timeout = 7")),
    ("cores", By("nix build .#cores", "--cores 7", "cores: 7")),
    (
        "experimental-features",
        Fails("nix config show", "--experimental-features a", "has to be some of"),
    ),
    (
        "extra-platforms",
        Without(
            "nix build --store ../to .#foreign",
            "--extra-platforms a-b",
            "needs the system `a-b`",
        ),
    ),
    ("fallback", In("settings_of_builds_and_collections")),
    ("keep-derivations", In("settings_of_builds_and_collections")),
    ("keep-going", In("settings_of_builds_and_collections")),
    ("keep-outputs", In("settings_of_builds_and_collections")),
    ("log-lines", By("nix build .#failing", "--log-lines 1", "Last 1 log lines")),
    ("max-free", In("little_space")),
    ("max-jobs", By("nix build .#failing", "--max-jobs 0", "local builds are disabled")),
    ("max-silent-time", In("limits_of_the_daemon_and_the_client")),
    ("min-free", In("little_space")),
    ("require-sigs", Fails("nix config show", "--no-require-sigs", "has to be 'true'")),
    ("sandbox", Fails("nix config show", "--no-sandbox", "has to be 'true'")),
    ("sandbox-fallback", Fails("nix config show", "--sandbox-fallback", "has to be 'false'")),
    ("sandbox-paths", In("settings_of_builds_and_collections")),
    ("substitute", In("caches_of_the_other_store")),
    ("substituters", In("caches_of_the_other_store")),
    ("system", By("nix eval --impure --expr builtins.currentSystem", "--system a-b", "\"a-b\"")),
    (
        "system-features",
        Without(
            "nix build --store ../to .#special",
            "--system-features special",
            "needs the feature `special`",
        ),
    ),
    ("tarball-ttl", In("a_lock_file_gets_the_present_source")),
    ("timeout", In("operations_have_the_results_of_nix")),
    (
        "trusted-public-keys",
        By("nix config show", "--trusted-public-keys a:b", "trusted-public-keys = a:b"),
    ),
    ("trusted-substituters", Fails("nix config show", "--trusted-substituters a", "has to be ''")),
    ("trusted-users", By("nix config show", "--trusted-users a", "trusted-users = a")),
    (
        "use-xdg-base-directories",
        By("nix config show", "--use-xdg-base-directories", "use-xdg-base-directories = true"),
    ),
    ("warn-dirty", By("nix config show", "--no-warn-dirty", "warn-dirty = false")),
];

const OTHERS: &[(&str, &[(&str, Shown)])] = &[
    (
        "nix build",
        &[
            ("--no-link", Omits("nix build FILE", "--no-link", "flake/result ")),
            ("--out-link", Writes("nix build FILE", "--out-link other", "flake/other ")),
            ("--print-out-paths", By("nix build FILE", "--print-out-paths", "-file\n\n")),
            ("--json", By("nix build DRV^*", "--json", "\"drvPath\":\"DRV\"")),
            ("--dry-run", Omits("nix build DRV^*", "--dry-run", "flake/result ")),
            ("--profile", Writes("nix build FILE", "--profile profile", "flake/profile-1-link")),
        ],
    ),
    (
        "nix copy",
        &[
            ("--from", Works("nix copy --to ../to OTHER", "--from ../full")),
            ("--to", Writes("nix copy --from ../full OTHER", "--to ../to", "toOTHER ")),
            ("--derivation", Writes("nix copy --to ../to DRV^*", "--derivation", "toDRV ")),
            ("--no-check-sigs", In("builds_on_another_machine")),
            ("--substitute-on-destination", In("caches_of_the_other_store")),
        ],
    ),
    (
        "nix daemon",
        &[
            ("--stdio", In("access_tokens_stay_here")),
            ("--max-connections", In("connections_of_a_user")),
        ],
    ),
    (
        "nix derivation show",
        &[("--recursive", By("nix derivation show .#needing", "--recursive", "\"name\":\"drv\""))],
    ),
    (
        "nix develop",
        &[
            ("--command", In("output_is_that_of_nix")),
            (
                "--profile",
                Writes("nix develop .#drv -c true", "--profile profile", "flake/profile-1-link"),
            ),
        ],
    ),
    (
        "nix eval",
        &[
            ("--apply", By("nix eval .#text", "--apply 'it: it + it'", "\"texttext\"")),
            ("--json", By("nix eval .#set", "--json", "{\"a\":1}")),
            ("--raw", Without("nix eval .#text", "--raw", "\"text\"")),
        ],
    ),
    (
        "nix flake archive",
        &[
            ("--impure", Not(INPUTS_ONLY)),
            ("--json", By("nix flake archive", "--json", "\"inputs\":{\"input\":")),
            ("--override-input", By("nix flake archive --json", OVERRIDE, "\"path\":\"SOURCE\"")),
        ],
    ),
    (
        "nix flake check",
        &[
            ("--impure", Works("nix flake check --no-build ../impure", "--impure")),
            ("--no-build", Without("nix flake check", "--no-build", "running 1 flake checks")),
            ("--all-systems", Fails("nix flake check", "--all-systems", "for another machine")),
            (
                "--override-input",
                Fails(
                    "nix flake check --no-build",
                    "--override-input input path:../broken",
                    "a broken input",
                ),
            ),
        ],
    ),
    (
        "nix flake lock",
        &[
            ("--impure", Not(INPUTS_ONLY)),
            ("--override-input", Writes("nix flake lock", OVERRIDE, "run/other")),
        ],
    ),
    (
        "nix flake metadata",
        &[
            ("--impure", Not(INPUTS_ONLY)),
            ("--json", By("nix flake metadata", "--json", "\"resolvedUrl\"")),
            (
                "--override-input",
                By("nix flake metadata --json", OVERRIDE, "\"path\":\"RUN/other\""),
            ),
        ],
    ),
    (
        "nix flake prefetch",
        &[
            ("--json", By("nix flake prefetch path:../other", "--json", "\"storePath\"")),
            (
                "--out-link",
                Writes("nix flake prefetch path:../other", "--out-link link", "flake/link "),
            ),
        ],
    ),
    (
        "nix flake show",
        &[
            ("--impure", Works("nix flake show ../impure", "--impure")),
            ("--json", By("nix flake show", "--json", "{\"built\":{\"type\":")),
            ("--all-systems", Fails("nix flake show", "--all-systems", "for another machine")),
            ("--override-input", By("nix flake show", OVERRIDE, "of-input-2")),
        ],
    ),
    (
        "nix flake update",
        &[("--flake", Writes("nix flake update", "--flake ../impure", "impure/flake.lock "))],
    ),
    (
        "nix hash convert",
        &[
            ("--hash-algo", Works("nix hash convert HASH", "--hash-algo sha256")),
            ("--to", By("nix hash convert sha256-HASH", "--to base16", "e3b0c442")),
        ],
    ),
    (
        "nix path-info",
        &[
            ("--all", By("nix path-info", "--all", "-file\n")),
            ("--recursive", By("nix path-info --derivation .#needing", "--recursive", "-drv.drv")),
            ("--derivation", By("nix path-info .#built", "--derivation", "-built.drv")),
            ("--size", By("nix path-info FILE", "--size", "120")),
            ("--closure-size", By("nix path-info FILE", "--closure-size", "120")),
            ("--human-readable", By("nix path-info --size FILE", "--human-readable", "0.1 KiB")),
            ("--help", By("nix path-info FILE", "--help", "Usage: nix path-info")),
            ("--sigs", By("nix path-info FILE", "--sigs", "ca:text:sha256:")),
            ("--json", By("nix path-info FILE", "--json", "\"narSize\":120")),
            ("--json-format", By("nix path-info --json FILE", "--json-format 2", "\"info\":{")),
        ],
    ),
    (
        "nix print-dev-env",
        &[(
            "--profile",
            Writes("nix print-dev-env .#drv", "--profile profile", "flake/profile-1-link"),
        )],
    ),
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
            ("--switch-generation", In("profiles_are_switched_as_by_nix")),
            ("--rollback", In("profiles_are_switched_as_by_nix")),
        ],
    ),
    ("nix-collect-garbage", &[("--delete-older-than", In("older_programs_change_the_store"))]),
    ("nix-daemon", &[("--stdio", In("answers_arrive_at_once"))]),
];

/// An option of a command. In its calls, `CALL` and `END` are replaced.
pub(crate) struct Row {
    pub(crate) command: String,
    pub(crate) option: String,
    pub(crate) shown: Shown,
    /// The call without the option, if there is one.
    pub(crate) call: String,
}

fn rows(command: &str, options: &[(&str, Shown)], call: &dyn Fn(&str) -> String) -> Vec<Row> {
    let row = |(option, shown): &(&str, Shown)| {
        let call = match shown {
            By(base, ..)
            | Without(base, ..)
            | Writes(base, ..)
            | Omits(base, ..)
            | Fails(base, ..)
            | Works(base, _) => call(base),
            In(_) | Not(_) => String::new(),
        };
        Row { command: command.to_owned(), option: (*option).to_owned(), shown: *shown, call }
    };
    options.iter().map(row).collect()
}

/// All options of all commands.
pub(crate) fn all() -> Vec<Row> {
    let mut all = Vec::new();
    for (command, options) in GLOBAL.iter().chain(OTHERS) {
        all.append(&mut rows(command, options, &str::to_owned));
    }
    for (command, start, end) in EVALUATING {
        let call = |base: &str| base.replace("CALL", start).replace("END", end).trim().to_owned();
        all.append(&mut rows(command, OF_EVALUATIONS, &call));
    }
    for (command, start) in OF_FLAKES {
        all.append(&mut rows(command, OF_ONE_FLAKE, &|base| base.replace("CALL", start)));
    }
    all
}

/// All settings, each as an option.
pub(crate) fn settings() -> Vec<Row> {
    rows("setting", SETTINGS, &str::to_owned)
}
