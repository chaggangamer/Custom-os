# Forking this into your own OS

This repository exists so you can take it, rename it, and keep building. That is a supported use, not a side effect.

## Legal

The code is MIT-licensed. Keep the copyright notice in `LICENSE` (replace the holder line with your own name or organization). The OSTD framework is an external dependency under MPL-2.0; using it as a dependency puts no obligations on the rest of your code, and its notices stay intact through Cargo's dependency metadata.

## Rename

The display name appears in these places:

1. `README.md`: title and description.
2. `kernel/src/lib.rs`: the boot greeting string.
3. `LICENSE`: the copyright holder line ("The CUSTOM OS Contributors").

Everything else deliberately refers to "this project" so a fork is a two-line change. Run this to confirm nothing was missed after your edits:

```
grep -ri "custom os" . --exclude-dir=.git --exclude-dir=target
```

The Cargo package is named `kernel` on purpose; rename it if you like, but nothing depends on the name.

## Then

Point the repository at your own remote (`git remote set-url origin ...`), adjust `OSDK.toml` QEMU settings to your taste, and start shaping the system. The milestone order in `README.md` is a suggestion.
