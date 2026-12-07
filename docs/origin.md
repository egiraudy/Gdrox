# How Gdrox Started

Gdrox began as a practical personal need and turned into an experiment in multi-model architecture design followed by 100% agentic implementation.

## The Motivation

- **Consolidating on Google Drive:** The original goal was to consolidate cloud storage onto Google rather than splitting files across multiple providers.
- **Missing Dropbox-style selective sync:** The official Google Drive desktop client does not support the Dropbox-style selective sync workflow I rely on—specifically, choosing exactly which folders and nested subdirectories are mirrored locally on disk while leaving the rest in the cloud.
- **No ideal off-the-shelf replacement:** A search for third-party alternatives turned up several existing apps, but each had shortcomings in reliability, selective sync granularity, safety guarantees, or native macOS integration.

## Multi-Model Architecture Bake-Off

Rather than jumping straight into code, I started by designing the system through an adversarial cross-review across three frontier models:

1. **Independent proposals:** Submitted the exact same initial prompt to **Gemini**, **Claude**, and **ChatGPT**, asking each to propose a complete architecture for a safe, reliable, Dropbox-style selective sync client for Google Drive.
2. **Cross-review and synthesis:** Shared all three proposals back with each model and asked them to critique the competing designs, point out failure modes, and borrow the strongest ideas from one another.
3. **Selecting the winning architecture:** Across the reviews—including Gemini's and ChatGPT's own critiques—**Claude's architecture was the clear winner**. Its emphasis on strict data-safety invariants (never calling permanent delete, holding local removals, treating uncertainty as pause/merge), a portable Rust core separated from thin OS adapters, Drive `file_id` as canonical identity, and a deterministic failure-injection simulator became the foundation for [specs/Gdrox architecture.md](../specs/Gdrox%20architecture.md).

## 100% Initial Implementation via Antigravity

Once the architecture was locked in, I added a concise set of initial user stories in [specs/Gdrox user stories.md](../specs/Gdrox%20user%20stories.md) covering onboarding, selective sync, dry-run safety, visibility, and two-way sync.

From that point on, **100% of the implementation was built through Antigravity**—from the initial workspace scaffolding through the portable Rust sync engine, Google Drive API v3 client (OAuth 2.0 PKCE + Service Account auth), deterministic simulator, CLI, macOS SwiftUI menu bar & dashboard app, Finder Sync controller, and packaging scripts—iterating directly through conversation while keeping the architecture and user-story specs continuously up to date.

At some point the author felt like trying Claude Code and fully switched to using it as the integration with GitHub felt more natural and easier.
