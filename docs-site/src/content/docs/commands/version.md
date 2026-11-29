---
title: git-med version
description: Display the installed git-med CLI version
---

## How to use
- `git-med version`
- `git-med --version`
- `git-med -V` / `git-med -v`

## What
Displays the installed `git-med` CLI version string (e.g., `git-med 0.1.0`).

## Git similarity
| Aspect | git-med | Git | Key Differences |
| --- | --- | --- | --- |
| Syntax | `git-med version`, `--version`, `-V`, `-v` | `git version`, `git --version`, `git -v` | Matches standard Git version reporting conventions. |
| Source of Version | Compiled from `Cargo.toml` package version (`CARGO_PKG_VERSION`) | Embedded Git build version string | Reflects the exact crate/release version of the binary. |
