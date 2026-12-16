# Forking this into your own OS

This repository exists so you can take it, rename it, and keep building. That is a supported use, not a side effect.

## What to rename or change

1. `README.md`: the title, the description, and the logo at `assets/logo.svg`.
2. `LICENSE`: the copyright holder line ("The CUSTOM OS Contributors") — put your own name or organisation there. The licence itself stays MIT unless you decide otherwise.
3. `kernel/src/lib.rs`: the boot greeting string.
4. `docs/LICENSES.md`: the prose names the projects this one builds on; keep the entries, reword the sentences.
5. Optional: the Cargo package name `kernel` in `kernel/Cargo.toml`. Nothing depends on the name; renaming it also renames OSDK's build artifacts.
6. Optional: the repository name, and the workflow name in `.github/workflows/ci.yml`.

Everything else deliberately refers to "this project" so a fork stays small. After your edits, only this guide, the logo asset, the rename-check script itself, and the git history should still contain the old name:

```
grep -ri "custom os" . --exclude-dir=.git --exclude-dir=target
```

## Prove the renamed copy still builds

```
scripts/check-fork-rename.sh /tmp/my-os-check
```

The script copies the repository to the scratch directory you name, applies the renames above with a placeholder name, and runs `cargo osdk build` there. It reports any leftover occurrence of the old name (this guide is expected to remain) and leaves the scratch copy in place for inspection.

## Legal

The code is MIT-licensed; replacing the holder line in `LICENSE` is all that is needed. The OSTD framework is an external dependency under MPL-2.0; using it as a dependency puts no obligations on the rest of your code, and its notices stay intact through Cargo's dependency metadata.

## Then

Point the repository at your own remote (`git remote set-url origin ...`), adjust the QEMU settings in `kernel/OSDK.toml` to your taste, and start shaping the system. The milestone order in `docs/ROADMAP.md` is a suggestion.
