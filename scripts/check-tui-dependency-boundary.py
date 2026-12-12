"""Verify the default and opt-in Cargo dependency graphs for this host."""
import subprocess


def packages(*feature_args):
    graph = subprocess.run(
        [
            "cargo",
            "tree",
            "--locked",
            "--package",
            "rejentt",
            "--prefix",
            "none",
            "--format",
            "{p}",
            "--color",
            "never",
            *feature_args,
        ],
        check=True,
        stdout=subprocess.PIPE,
        text=True,
        encoding="utf-8",
    ).stdout
    return {line.split(maxsplit=1)[0] for line in graph.splitlines() if line.strip()}


def main():
    default = packages()
    opt_in = packages("--features", "tui")
    required = {"ratatui", "crossterm"}
    missing = required - opt_in
    leaked = {
        name for name in default
        if name in required or name.startswith(("ratatui-", "crossterm_"))
    }
    if "rejentt" not in default or "rejentt" not in opt_in:
        raise SystemExit("Cargo did not report Rejentt in both dependency graphs")
    if leaked:
        raise SystemExit(f"Default Rejentt graph includes TUI dependencies: {', '.join(sorted(leaked))}")
    if missing:
        raise SystemExit(f"Opt-in TUI graph is missing: {', '.join(sorted(missing))}")
    print("Default graph excludes TUI dependencies; the opt-in graph includes both.")


if __name__ == "__main__":
    main()
