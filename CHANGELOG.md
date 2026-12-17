# Changelog

All notable changes to OmniPHP are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.0.1] - 2026-12-17

### Added
- **Live sharing progress and cancellation**: Sharing a site now displays each step as it runs (Start Cloudflare tunnel, Connect to Cloudflare, Wait for DNS to propagate, Verify site is reachable) with a **Cancel** button, without blocking the rest of the app.

### Changed
- **DNS and reachability verification before showing shared links**: OmniPHP now waits for `cloudflared` to register its connection, polls `trycloudflare.com`'s authoritative DNS directly (with a DoH fallback) for up to 5 minutes so Windows/browser DNS caches are not poisoned with `NXDOMAIN`, and checks that the site responds over HTTPS before revealing the public URL.
- **Updated `cloudflared` to 2026.12.2**: Upgraded the bundled `cloudflared` binary and pinned checksum in `runtimes.json`.

## [1.0.0] - 2026-12-04

First stable release of OmniPHP.

### Added
- **Custom MySQL configuration (`etc\mysql\custom.ini`)**: Generated `etc\mysql\my.ini` now includes `etc\mysql\custom.ini` via `!include`, allowing persistent custom directives (such as `sql-mode=""`) that survive service restarts and config regeneration.
- **One-click `my.ini` editor**: Added a **my.ini** button to the MySQL row on the Services page that creates a starter `etc\mysql\custom.ini` if missing and opens it in the bundled Notepad++ (falling back to Windows Notepad).

## [1.0.0-beta.1] - 2026-11-22

First public beta of OmniPHP.

### Added
- **Per-site PHP configuration**: Choose a PHP version, enabled extensions, `php.ini` overrides, and document root independently per site via Apache `mod_fcgid`.
- **Automatic site discovery and HTTPS**: Top-level folders in `www\` are served automatically at `https://<folder>.test` with locally issued certificates backed by a one-time trusted CA and managed Windows hosts block.
- **New-site wizard**: Scaffold Blank, WordPress, Laravel, CodeIgniter 4, Symfony, and PrestaShop projects with optional automatic MySQL database creation.
- **Managed local services**: One-click control for Apache (2.4.71 + `mod_fcgid` 2.3.10), MySQL (8.4.3), Mailpit (1.22.3), and Redis (5.0.14.1) running cleanly inside a Windows job object.
- **In-app PHP downloads**: Download additional checksum-verified PHP builds from `windows.php.net`.
- **Developer tools**: Site-scoped terminal with matching PHP/Composer/MySQL/Redis/Git on `PATH`, integrated Adminer database browser, Cloudflare quick-tunnel sharing, one-click elevated Windows `hosts` editing, and service/PHP log links.
- **Desktop integration & CLI**: System tray icon, optional start with Windows / start minimized / autostart services, light and dark themes, single-instance locking, and headless CLI commands (`apply`, `serve`, `setup`, `new`).
- **Complete Windows installer**: User-level Inno Setup installer bundling OmniPHP with pinned, SHA-256-verified runtimes (`runtimes.json`).

[1.0.1]: https://github.com/pedrazadixon/OmniPHP/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/pedrazadixon/OmniPHP/compare/v1.0.0-beta.1...v1.0.0
[1.0.0-beta.1]: https://github.com/pedrazadixon/OmniPHP/releases/tag/v1.0.0-beta.1
