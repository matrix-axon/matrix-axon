#!/usr/bin/env python3
"""Assert that .pre-commit-config.yaml says what the docs say it says.

Two checks, both about the config drifting from something that claims to
describe it.

## 1. The `files` regexes select what they claim

A hook whose filter matches nothing is worse than no hook: it reports success on
every push. That is what #180 was -- `web-lint`, `web-test` and `web-build`
filtered on `^(...|clients/web/|...)$`, and `clients/web/` inside a `$`-anchored
group matches only the literal string `clients/web/`, never a real path like
`clients/web/src/app.tsx`. Those three passed for months without running once.

Nothing about that is visible in review, and `pre-commit run --all-files` hides
it as well, because that path bypasses the filters entirely. So the filters get
a test.

Selection here mirrors pre-commit's own: `re.search(files, filename)` for the
include and the same for `exclude` (`pre_commit.commands.run.classify_files`).

Scope is the `repo: local` hooks. A remote repo's hooks carry their own filters
upstream, combined with a `types:` selector that a regex-only model cannot
represent -- guessing at those would assert something this script does not
actually check.

## 2. Hook ids named in prose still exist

AGENTS.md and CONTRIBUTING.md deliberately do *not* enumerate the gate -- they
point at `.pre-commit-config.yaml`, because a prose copy of the list is a second
list to keep in sync, which is the failure ADR 0092 exists to end. (An earlier
version of this script instead asserted that both docs listed every hook in
order. That worked, but it was enforcing agreement between three copies rather
than removing two of them.)

What the docs do name is individual ids, in `SKIP=<id>` examples. Those are the
one place prose can go stale invisibly: rename `cargo-test` and every
`SKIP=cargo-test` in the tree silently becomes a no-op that still looks like it
skips something. So every `SKIP=<id>` in the docs and in the config's own header
must name a hook that exists.

Usage: scripts/check-hook-filters.py [<config>]
"""

from __future__ import annotations

import importlib.util
import re
import sys
from pathlib import Path

import yaml

# (path, exactly the local hook ids that must select it).
#
# Add a row when you add a hook or widen a filter. A row that goes stale fails
# loudly, which is the point -- the failure mode being tested is silence.
#
# hook-commands is not named in these sets. Its path list lives in
# check-hook-commands.py. main() adds that hook to every path on the list and
# synthesizes a {hook-commands} case for a watched path that has no row. A
# watched path that another hook also selects must have a real row; the
# synthesized case fails on purpose so those other hooks stay visible.
CASES: list[tuple[str, set[str]]] = [
    # The #180 regression: a real web source file must reach every web hook.
    ("clients/web/src/app.tsx", {"prettier", "web-lint", "web-test", "web-build"}),
    ("clients/web/src/stores/invites.ts", {"prettier", "web-lint", "web-test", "web-build"}),
    ("clients/web/src/app.css", {"prettier", "web-lint", "web-test", "web-build"}),
    # A manifest change additionally reinstalls, re-checks peers, and re-checks
    # the generated API client.
    (
        "clients/web/package.json",
        {
            "prettier",
            "bundle-version",
            "web-install",
            "web-peers",
            "web-api-schema",
            "tauri-versions",
            "web-lint",
            "web-test",
            "web-build",
        },
    ),
    # Either lockfile can move a Tauri crate or its JS package on its own, so
    # both reach the crate/JS major.minor check (#1506). The shell's
    # Cargo.lock reaches the shell's cargo hooks too.
    (
        "clients/web/pnpm-lock.yaml",
        {
            "web-install",
            "web-peers",
            "web-api-schema",
            "tauri-versions",
            "web-lint",
            "web-test",
            "web-build",
        },
    ),
    (
        "clients/web/src-tauri/Cargo.lock",
        {"shell-fmt", "shell-clippy", "shell-rustdoc", "shell-test", "tauri-versions"},
    ),
    (
        "clients/web/pnpm-workspace.yaml",
        {"prettier", "web-install", "web-peers", "web-lint", "web-test", "web-build"},
    ),
    # Generated and vendored files are excluded from prettier but still build.
    ("clients/web/src/api/schema.d.ts", {"web-api-schema", "web-lint", "web-test", "web-build"}),
    ("clients/web/dist/index.html", {"web-lint", "web-test", "web-build"}),
    # The schema contract is consumed by the build, not by lint or unit tests.
    (
        "openapi/openapi.json",
        {"web-api-schema", "share-contract", "web-build", "openapi-compat"},
    ),
    # WireSchemas.swift fingerprints link_preview.rs whole, so the server's
    # preview policy reaches the share-contract check as well as the rust hooks.
    (
        "crates/axon-core/src/link_preview.rs",
        {"rustfmt", "rust-clippy", "rustdoc", "cargo-test", "share-contract"},
    ),
    (
        "clients/web/src-tauri/incoming-share/Sources/AxonIncomingShare/WireSchemas.swift",
        {"share-contract"},
    ),
    (
        "clients/web/scripts/share-contract.mjs",
        {"prettier", "share-contract", "web-lint", "web-test", "web-build"},
    ),
    (
        "clients/web/scripts/check-tauri-versions.mjs",
        {"prettier", "tauri-versions", "web-lint", "web-test", "web-build"},
    ),
    # The check imports it, so a change to it re-runs the check.
    (
        "clients/web/scripts/is-entry-point.mjs",
        {"prettier", "tauri-versions", "web-lint", "web-test", "web-build"},
    ),
    # The gateway also reads the shared mobile delivery fixture.
    ("gateway/internal/prototype/contract.go", {"gateway-prototype"}),
    ("gateway/go.mod", {"gateway-prototype"}),
    ("gateway/go.sum", {"gateway-prototype"}),
    ("gateway/check.sh", {"gateway-prototype"}),
    ("gateway/README.md", {"gateway-prototype", "markdown-no-liquid", "prettier"}),
    (".github/workflows/gateway-prototype.yml", {"gateway-prototype"}),
    ("tests/fixtures/mobile-push-delivery.json", {"gateway-prototype", "rustfmt", "rust-clippy", "rustdoc", "cargo-test"}),
    # Rust sources reach every rust hook...
    ("crates/axon-store/src/lib.rs", {"rustfmt", "rust-clippy", "rustdoc", "cargo-test"}),
    ("clients/tui/src/app/rooms.rs", {"rustfmt", "rust-clippy", "rustdoc", "cargo-test"}),
    ("crates/axon-api/Cargo.toml", {"rustfmt", "rust-clippy", "rustdoc", "cargo-test"}),
    ("Cargo.lock", {"rustfmt", "rust-clippy", "rustdoc", "cargo-test"}),
    # ...including the fixtures axon-sync `include_str!`s, which the old filter
    # missed entirely.
    ("tests/fixtures/decryption/utd_encrypted_event.json", {"rustfmt", "rust-clippy", "rustdoc", "cargo-test"}),
    # ...and docs and binary fixtures under the same trees reach *no rust hook*.
    # A full `cargo clippy --all-features --all-targets` is minutes and a README
    # cannot change a compilation unit. They do reach prettier, which is the
    # point of these two rows: the rust filter must not claim them and the
    # markdown filter must.
    ("crates/axon-store/README.md", {"markdown-no-liquid", "prettier"}),
    ("clients/tui/README.md", {"markdown-no-liquid", "prettier"}),
    ("smoke/local-stack/corpus/media/avatar.png", set()),
    # Migrations are BOTH an immutability-checked input and a rust build input:
    # migrations.rs embeds the directory with `include_dir!`, so a .sql edit
    # changes the compiled checksums (ADR 0092). An earlier draft of this file
    # asserted `{"migrations-immutable"}` alone, which is exactly the kind of
    # near-miss these cases exist to pin down.
    (
        "crates/axon-store/migrations/20260101000000_init.sql",
        {"rustfmt", "rust-clippy", "rustdoc", "cargo-test"},
    ),
    # The Tauri shell (ADR 0102, M-W12) is its own cargo workspace, excluded
    # from the root one, so it reaches the *shell* rust hooks and neither the
    # workspace rust hooks nor the pnpm hooks. Getting either half wrong is
    # silent: a src-tauri edit would either escape every gate, or drag a full
    # `pnpm build` behind a change to a Rust file it does not affect.
    (
        "clients/web/src-tauri/src/lib.rs",
        {"shell-fmt", "shell-clippy", "shell-rustdoc", "shell-test"},
    ),
    (
        "clients/web/src-tauri/Cargo.toml",
        {"shell-fmt", "shell-clippy", "shell-rustdoc", "shell-test"},
    ),
    # The in-repo transport plugin (ADR 0127) is a member of the shell's
    # workspace, so its sources and test fixtures reach the shell hooks too.
    (
        "clients/web/src-tauri/axon-http/src/transport.rs",
        {"shell-fmt", "shell-clippy", "shell-rustdoc", "shell-test"},
    ),
    (
        "clients/web/src-tauri/axon-http/testdata/localhost.cert.der",
        {"shell-fmt", "shell-clippy", "shell-rustdoc", "shell-test"},
    ),
    # Its build script rewrites these on every build; not ours to format.
    ("clients/web/src-tauri/axon-http/permissions/schemas/schema.json", set()),
    # tauri.conf.json is a compile-time input: `tauri::generate_context!()`
    # embeds it, so changing it changes the binary. It is also prettier's.
    (
        "clients/web/src-tauri/tauri.conf.json",
        {"prettier", "shell-fmt", "shell-clippy", "shell-rustdoc", "shell-test"},
    ),
    # The icon source and its generated set both reach the coupling check, and
    # neither reaches a compiler: they are artwork, not code. `icons/` is
    # prettier-excluded along with the rest of src-tauri.
    # The shared icon master and both generated sets reach the coupling check.
    # The master lives in `public/` because the browser loads it directly; it
    # is also what `tauri icon` rasterises the desktop set from, so there is
    # one artwork file rather than two that can disagree.
    # `public/` is part of the web app, so these also reach the web hooks --
    # that is the existing filter working, not an accident. Prettier has no
    # parser for .svg or .png and does not select them.
    (
        "clients/web/public/favicon.svg",
        {"icons-regenerated", "web-lint", "web-test", "web-build"},
    ),
    (
        "clients/web/public/icon-180.png",
        {"icons-regenerated", "web-lint", "web-test", "web-build"},
    ),
    ("clients/web/src-tauri/icons/128x128.png", {"icons-regenerated"}),
    # Brand marks for documents and slides. Derived from the same master, so
    # they drift the same way; outside clients/ because they are not part of
    # any client.
    ("docs/brand/axon-mark-dark.png", {"icons-regenerated"}),
    # Cargo build output is not ours -- not linted, not formatted, not a gate.
    ("clients/web/src-tauri/target/debug/build/x/out/__global-api-script.js", set()),
    # JavaScript the shell injects (ADR 0105) is the one thing under src-tauri
    # that `pnpm lint` runs eslint over, and CI lints it: it must reach
    # web-lint, and nothing that builds or tests the web app. Generated output
    # under gen/ is never ours, whatever its extension.
    (
        "clients/web/src-tauri/android/insets.js",
        {"prettier", "web-lint"},
    ),
    ("clients/web/src-tauri/gen/android/app/src/main/assets/x.js", set()),
    # ...but the root workspace's own manifest still gates the workspace hooks
    # even though it now names src-tauri in `exclude`.
    # bundle-version too: the release version lives here and the web client's copy must follow.
    ("Cargo.toml", {"rustfmt", "rust-clippy", "rustdoc", "cargo-test", "bundle-version"}),
    # .cargo/config.toml can carry rustflags and target overrides, so it is a
    # rust build input even though it holds only aliases today.
    (".cargo/config.toml", {"rustfmt", "rust-clippy", "rustdoc", "cargo-test"}),
    # ADRs are numbered-checked but deliberately not prettier-formatted.
    ("docs/adr/0092-unified-pre-push-gate.md", {"adr-numbers", "markdown-no-liquid"}),
    ("docs/client-parity.md", {"markdown-no-liquid", "prettier"}),
    ("docs/mvp/prd.md", {"markdown-no-liquid", "prettier"}),
    # Generated wholesale by scripts/generate-thirdparty.sh; not ours to format,
    # but still scanned for Liquid syntax like every markdown file.
    ("THIRDPARTY.md", {"markdown-no-liquid"}),
    ("clients/web/src-tauri/THIRDPARTY.md", {"markdown-no-liquid"}),
    # Also generated, and shipped inside the desktop installers via
    # `bundle.resources` -- desktop-build.yml regenerates and diffs it, so no
    # local hook needs to.
    ("build/THIRDPARTY-desktop", set()),
    ("LICENSE.md", {"markdown-no-liquid"}),
    # Prepended verbatim by scripts/release-notes.sh from GitHub's generated
    # notes, which prettier would rewrite; checking it failed every rebase
    # across a release on a file the branch never touched. It is still scanned
    # for Liquid syntax: release-notes.sh escapes braces, and this proves it.
    ("CHANGELOG.md", {"markdown-no-liquid"}),
    ("scripts/check-hook-filters.py", {"hook-filters"}),
    # The notification escaping: the module, its test, and every caller that
    # interpolates through it. Deliberately narrow -- it must not claim the
    # other scripts/ entries above, which no local hook selects.
    ("scripts/lib/markdown-escape.jq", {"notify-escaping"}),
    ("scripts/check-notify-escaping.sh", {"notify-escaping"}),
    ("scripts/send-matrix-notification.sh", {"notify-escaping"}),
    ("scripts/notify-smoke-result.sh", {"notify-escaping"}),
    (".github/workflows/notify-opened.yml", {"notify-escaping"}),
    # Editing the config re-runs everything it could invalidate, including this.
    (
        ".pre-commit-config.yaml",
        {
            "prettier",
            "gateway-prototype",
            "web-lint",
            "web-test",
            "web-build",
            "rustfmt",
            "rust-clippy",
            "rustdoc",
            "cargo-test",
            "hook-filters",
        },
    ),
    # Watched so a `SKIP=<id>` example edited into any of them is checked
    # (see SKIP_EXAMPLE and PROSE_NAMING_HOOKS below).
    ("AGENTS.md", {"hook-filters", "markdown-no-liquid", "prettier"}),
    ("CONTRIBUTING.md", {"hook-filters", "markdown-no-liquid", "prettier"}),
    ("scripts/setup-hooks.sh", {"hook-filters"}),
    # The rust workflows are rust inputs (the filter names them). hook-commands
    # is added from the command check's path list. cross-build.yml is a rust
    # input because it repeats those steps. desktop-build.yml is a shell input.
    # The migrations and OpenAPI workflows are on the command-check list and
    # have no row here: nothing else local selects them.
    (
        ".github/workflows/lint-and-clippy.yml",
        {"rustfmt", "rust-clippy", "rustdoc", "cargo-test"},
    ),
    (
        ".github/workflows/lint-and-test.yml",
        {"rustfmt", "rust-clippy", "rustdoc", "cargo-test"},
    ),
    (
        ".github/workflows/cross-build.yml",
        {"rustfmt", "rust-clippy", "rustdoc", "cargo-test"},
    ),
    (
        ".github/workflows/desktop-build.yml",
        {"shell-fmt", "shell-clippy", "shell-rustdoc", "shell-test"},
    ),
    # The web workflow is a web input. hook-commands is added from the path list.
    (
        ".github/workflows/web-lint-and-test.yml",
        {"web-api-schema", "web-lint", "web-test", "web-build"},
    ),
    # This hook's own files filter selects the command check, so the row names
    # hook-filters. hook-commands is added because the path is on its list.
    (
        "scripts/check-hook-commands.py",
        {"hook-filters", "rustfmt", "rust-clippy", "rustdoc", "cargo-test"},
    ),
    # The runner execs every gated hook entry. The rust filter selects it so
    # rust-changed cannot skip the required steps. Shell and web CI select it
    # through workflow path lists, which this script does not model.
    (
        "scripts/ci/run-hook-entry.py",
        {"gateway-prototype", "rustfmt", "rust-clippy", "rustdoc", "cargo-test"},
    ),
    # Nothing local claims this workflow file; actionlint does, and it is out
    # of scope here (see the module docstring). A hook-commands filter wide
    # enough to select every workflow would claim this one and fail.
    (".github/workflows/smoke.yml", set()),
    ("README.md", {"markdown-no-liquid", "prettier"}),
]

# Hooks that intentionally have no `files` filter, i.e. run on every push.
# Keep this list short and explicit; an unfiltered hook is a cost everyone pays.
#   smoke-gate           returns immediately unless RUN_SMOKE names a lane
#   migrations-immutable sub-second, and a filter would skip the edit-then-
#                        revert-in-one-push case the script exists to catch
ALWAYS_RUN = {"smoke-gate", "migrations-immutable"}

# Files whose prose names hook ids. They are not required to mention any, and
# they must not enumerate the gate -- the config is the list. This only asks
# that whatever they *do* name exists.
PROSE_NAMING_HOOKS = (
    "AGENTS.md",
    "CONTRIBUTING.md",
    ".pre-commit-config.yaml",
    "scripts/setup-hooks.sh",  # prints the same escape hatch after installing
    # The ADR carries three SKIP=cargo-test examples of its own. Omitting it
    # meant a rename could update every watched file, pass green, and leave the
    # one document that explains why that cannot happen holding stale ids.
    "docs/adr/0092-unified-pre-push-gate.md",
)

# `SKIP=cargo-test` matches; the `SKIP=<hook-id>` placeholder does not, because
# `<` is outside the character class.
SKIP_EXAMPLE = re.compile(r"SKIP=([a-z][a-z0-9-]*)")

# Hooks carrying `fail_fast: true`, and the expensive hooks each one exists to
# short-circuit. `fail_fast` only stops hooks that come *after* it, so the
# guarantee is really about file order -- reorder the file and the gate keeps
# passing while silently protecting nothing.
FAIL_FAST_GATES = {
    "rustfmt": ("rust-clippy", "rustdoc", "cargo-test"),
    "web-lint": ("web-test", "web-build"),
    "shell-fmt": ("shell-clippy", "shell-rustdoc", "shell-test"),
}


def skip_examples(path: str) -> set[str] | None:
    """Hook ids named in `SKIP=<id>` examples, or None if the file is missing."""
    try:
        with open(path) as fh:
            return set(SKIP_EXAMPLE.findall(fh.read()))
    except FileNotFoundError:
        return None


def selected(hooks: dict[str, dict], path: str) -> set[str]:
    # Deliberately a copy of pre-commit's include/exclude logic rather than an
    # import of it. `pre_commit.commands.run` is a private module with no
    # stability promise, and coupling this check to it would mean a pre-commit
    # bump could break the guard that protects the gate. The contract being
    # mirrored is one documented line -- `re.search` on `files`, then on
    # `exclude` -- so a copy is cheaper to own than the dependency. The
    # `types:` guard in main() is what keeps that copy honest: a hook using a
    # selector this does not model is rejected rather than silently mismodeled.
    out = set()
    for hook_id, hook in hooks.items():
        include = hook.get("files")
        if not include or not re.search(include, path):
            continue
        exclude = hook.get("exclude")
        if exclude and re.search(exclude, path):
            continue
        out.add(hook_id)
    return out


def _load_command_checker():
    """The command check owns the path list. This file must not copy it."""
    path = Path(__file__).resolve().parent / "check-hook-commands.py"
    spec = importlib.util.spec_from_file_location("check_hook_commands", path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {path}")
    module = importlib.util.module_from_spec(spec)
    # dataclasses looks the class's module up in sys.modules during exec.
    sys.modules["check_hook_commands"] = module
    try:
        spec.loader.exec_module(module)
    except BaseException:
        sys.modules.pop("check_hook_commands", None)
        raise
    return module


def main() -> int:
    config = sys.argv[1] if len(sys.argv) > 1 else ".pre-commit-config.yaml"
    with open(config) as fh:
        parsed = yaml.safe_load(fh)

    hooks = {
        h["id"]: h
        for repo in parsed["repos"]
        if repo.get("repo") == "local"
        for h in repo["hooks"]
    }
    if not hooks:
        print(f"{config}: no local hooks found -- did the file move?", file=sys.stderr)
        return 2

    problems = []

    # `types:`/`types_or:` would make the regex model above incomplete, so a
    # local hook may not use one without teaching this script about it first.
    typed = {i for i, h in hooks.items() if {"types", "types_or", "exclude_types"} & h.keys()}
    if typed:
        problems.append(
            f"local hooks using a types selector this script does not model: {sorted(typed)}"
        )

    unfiltered = {i for i, h in hooks.items() if not h.get("files")}
    if unfiltered - ALWAYS_RUN:
        problems.append(
            f"local hooks with no files filter: {sorted(unfiltered - ALWAYS_RUN)} "
            f"(only {sorted(ALWAYS_RUN)} may run unfiltered)"
        )

    try:
        watched = set(_load_command_checker().watched_paths())
    except (Exception, SystemExit) as exc:
        print(f"could not load scripts/check-hook-commands.py: {exc}", file=sys.stderr)
        return 2

    covered = {hook_id for _, expected in CASES for hook_id in expected}
    # The command check generates this hook's cases. A hand-written row would
    # be a second list.
    covered.add("hook-commands")
    untested = set(hooks) - covered - ALWAYS_RUN
    if untested:
        problems.append(f"local hooks with no case in CASES: {sorted(untested)}")

    unknown = covered - set(hooks)
    if unknown:
        problems.append(f"CASES names hooks that do not exist: {sorted(unknown)}")

    # `fail_fast` is a claim about order, so check the order.
    ordered = [h["id"] for repo in parsed["repos"] for h in repo["hooks"]]
    declared = {
        h["id"] for repo in parsed["repos"] for h in repo["hooks"] if h.get("fail_fast")
    }
    if declared != set(FAIL_FAST_GATES):
        problems.append(
            f"hooks with fail_fast: {sorted(declared)} but FAIL_FAST_GATES "
            f"describes {sorted(FAIL_FAST_GATES)} -- keep them in step"
        )
    for gate, gated in FAIL_FAST_GATES.items():
        if gate not in ordered:
            problems.append(f"FAIL_FAST_GATES names a hook that does not exist: {gate}")
            continue
        for other in gated:
            if other not in ordered:
                problems.append(f"{gate} is declared to gate {other}, which does not exist")
            elif ordered.index(other) < ordered.index(gate):
                problems.append(
                    f"{gate} has fail_fast but runs after {other}, so it gates nothing"
                )

    # A `SKIP=<id>` example naming a hook that no longer exists still reads like
    # a working incantation, and silently skips nothing. Remote hooks count.
    all_ids = set(ordered)
    for doc in PROSE_NAMING_HOOKS:
        named = skip_examples(doc)
        if named is None:
            problems.append(f"{doc}: not found -- SKIP= examples unchecked")
            continue
        stale = named - all_ids
        if stale:
            problems.append(f"{doc}: SKIP= names hooks that do not exist: {sorted(stale)}")

    for problem in problems:
        print(problem, file=sys.stderr)

    case_paths = {path for path, _ in CASES}
    failures = 0

    def fail(path: str, got: set[str], expected: set[str], note: str = "") -> None:
        nonlocal failures
        failures += 1
        print(f"FAIL {path}", file=sys.stderr)
        print(f"     selected {sorted(got)}", file=sys.stderr)
        print(f"     expected {sorted(expected)}", file=sys.stderr)
        if note:
            print(f"     {note}", file=sys.stderr)

    for path, expected in CASES:
        got = selected(hooks, path)
        expected = set(expected)
        if path in watched:
            expected.add("hook-commands")
        if got != expected:
            fail(path, got, expected)

    for path in sorted(watched - case_paths):
        got = selected(hooks, path)
        expected = {"hook-commands"}
        if got != expected:
            note = ""
            if got - expected:
                note = "another hook selects this path; add a CASES row for it"
            elif "hook-commands" not in got:
                note = "hook-commands files filter does not select this watched path"
            fail(path, got, expected, note)

    if failures or problems:
        print(
            f"\n{failures} path(s) mis-selected, {len(problems)} structural problem(s).",
            file=sys.stderr,
        )
        return 1

    checked = len(CASES) + len(watched - case_paths)
    print(f"hook filters ok ({checked} paths, {len(hooks)} local hooks)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
