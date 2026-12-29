# unidb task runner: add or fix a recipe here instead of running tools directly.

set shell := ["bash", "-uc"]
set positional-arguments

[doc("list recipes")]
default:
    @just --list --unsorted

[doc("install the skills pinned in apm.yml and vendored in .apm/skills")]
install-skills:
    uvx --from apm-cli==0.34.0 apm install --target claude,codex
    for dir in .claude/skills .agents/skills; do \
        mkdir -p $dir/denrei && curl -fsSL https://denrei.dev/.well-known/agent-skills/denrei.tar.gz | tar xz -C $dir/denrei; \
    done

[doc("build the app; pass --release for frame times")]
build *args:
    scripts/cargo.sh build "$@"

[doc("run the app; pass --release for frame times")]
run *args:
    cargo run "$@"

[doc("clippy, warnings are errors")]
lint *args:
    scripts/cargo.sh clippy --all-targets "$@" -- -D warnings

[doc("format the code; --check only reports")]
fmt *args:
    scripts/cargo.sh fmt "$@"

[doc("run the tests, e.g. just test --test read_only")]
test *args:
    scripts/cargo.sh test "$@"

[doc("serve the mockup on localhost")]
mockup port="8771":
    python3 -m http.server {{port}} --bind 127.0.0.1 -d docs/mockups

[doc("run all tests, PostgreSQL and MySQL in throwaway containers")]
test-servers *args:
    scripts/test-servers.sh "$@"
