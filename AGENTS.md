# Repository Guidelines

## Project Structure & Module Organization

OmegaCommander is a dual-pane desktop file manager built with Rust and `eframe`/`egui`. The binary starts in `src/main.rs`. `src/app.rs` coordinates application state, shortcuts, and dialogs. `src/pane.rs` handles pane navigation and rendering, and `src/entries.rs` handles directory listings, sorting, and filtering. `src/ops.rs` implements filesystem operations and recursive search, while `src/viewer.rs` implements the text and hex viewer. Configuration, external launching, icons, and theming live in `src/config.rs`, `src/launch.rs`, `src/icons.rs`, and `src/theme.rs`. The root `README.md` documents usage and displays `review.png`.

## Build, Test, and Development Commands

Use a current stable Rust toolchain. The project uses edition 2024, and the locked `eframe` and `egui` versions require Rust 1.95. See the README for Linux windowing packages and platform setup.

- `cargo run --locked` builds and launches the desktop app in debug mode.
- `cargo build --release --locked` builds the optimized binary in `target/release/`.
- `cargo test --locked` runs the full unit test suite.
- `cargo fmt --all -- --check` reports formatting differences, and `cargo clippy --locked --all-targets` checks the binary and tests for lint issues.

## Coding Style & Naming Conventions

Use four-space indentation, `snake_case` for modules and functions, `UpperCamelCase` for types, and `SCREAMING_SNAKE_CASE` for constants. Keep formatting changes scoped to edited code. Use `Path` and `PathBuf` for filesystem paths and preserve platform-specific `#[cfg]` gates. Follow the existing `run_*` and `spawn_*` pattern in `src/ops.rs` to keep long operations off the UI thread.

## Testing Guidelines

Keep `#[test]` cases in the owning module’s `#[cfg(test)] mod tests` block. Name tests for the behavior they check, such as `delete_does_not_follow_symlinks`. Use `tempfile::tempdir()` for filesystem fixtures and synchronous `run_*` functions for operation logic. Run `cargo test --locked ops::tests` for focused checks. Exercise affected shortcuts or dialogs manually with disposable files for UI changes.

## Commit & Pull Request Guidelines

Follow Conventional Commits when creating commits or drafting commit messages. Use `type: description` or `type(scope): description` with a short, action-oriented description. Choose the type that best describes the change. Common types include the following.

- `docs` for documentation changes
- `fix` for bug fixes
- `feat` for new features
- `chore` for routine maintenance

In pull requests, summarize the behavior change, list verification steps, link related issues when available, and attach screenshots for visible changes. Update `README.md` when shortcuts, configuration, or setup instructions change.
