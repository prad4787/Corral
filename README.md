<p align="center"><img src="docs/images/icon.svg" width="112" alt=""></p>
<h1 align="center">Corral</h1>
<p align="center">A free, open-source local PHP development environment for macOS.</p>
<p align="center"><a href="https://github.com/prad4787/Corral/releases/latest"><b>Download</b></a> · <a href="#install">Install</a> · <a href="#command-line">Command line</a> · <a href="docs/FEATURES.md">All features</a></p>

![Corral's services screen](docs/images/services.png)

Point Corral at your projects folder and each project gets its own `https://name.test` address. Databases, mail, dumps and logs are in the same app. Everything is free and MIT-licensed, with no account and no telemetry.

## What it does

- **Sites:** every folder becomes `<folder>.test`, with trusted local HTTPS. Laravel, WordPress, Symfony, Statamic, Craft and static sites are detected.
- **PHP and Node:** several versions side by side, a PHP version per site, PHP settings in the app.
- **Databases:** MySQL, PostgreSQL, Valkey (Redis-compatible) and MongoDB, with passwords. Back up and restore MySQL, PostgreSQL and Valkey.
- **Database tools:** Adminer, phpMyAdmin, pgweb and Redis Commander.
- **Mail catcher:** see every email your app sends; nothing is delivered.
- **Dumps:** `dump()` and `dd()` output in its own window, plus Laravel queries, jobs, cache and HTTP calls.
- **Also:** log viewer, queue and scheduler processes, public sharing through Cloudflare, a CLI, and a read-only MCP server for coding agents.

| Mail | Dumps |
|---|---|
| ![Mail catcher](docs/images/mail.png) | ![Dump viewer](docs/images/dumps.png) |

## Install

Needs macOS 13 or later.

1. Download the `.dmg` from the [latest release](https://github.com/prad4787/Corral/releases/latest): `arm64` for Apple silicon, `x86_64` for Intel.
2. Drag Corral to Applications and open it. macOS will block it, because the builds are not notarized by Apple yet.
3. Go to **System Settings → Privacy & Security** and click **Open Anyway**. You do this once.
4. Follow the setup steps in the app. macOS asks for your password once, to set up `.test` domains, HTTPS and ports 80/443.

To remove everything again, choose **Settings → Uninstall Corral…** in the app.

## Good to know

Corral is young (0.x). Keep your own backups of data you care about.

- PHP comes from [static-php.dev](https://static-php.dev), which publishes no checksums, so those downloads can't be verified. Caddy, Composer, Node and the databases are checked against checksums.
- MySQL and MongoDB need Apple silicon for now, and the MySQL build is made for macOS 15. On Intel, use PostgreSQL or Valkey.
- PostgreSQL and Valkey are compiled on your Mac. That takes a few minutes and needs the Xcode command line tools.

Found a problem? [Open an issue](https://github.com/prad4787/Corral/issues).

## Command line

The release also has a standalone `corral` command.

```sh
corral park ~/Sites          # every folder becomes <folder>.test
corral isolate 8.3           # pin this project to PHP 8.3
corral service add mysql     # install and start MySQL
corral db create my_app
corral share                 # public URL until Ctrl-C
corral doctor                # check for common problems
```

## Build from source

You need Rust, Node 24 and pnpm.

```sh
pnpm -C app install
pnpm -C app tauri dev        # desktop app
cargo build -p corral-cli    # command line
```

The [roadmap](docs/PLAN.md) lists what is done and what is next. Read [CONTRIBUTING.md](CONTRIBUTING.md) before sending a pull request.

## License

MIT. See [LICENSE](LICENSE). Corral downloads PHP, databases and tools from their own projects, under [their own licenses](docs/FEATURES.md#third-party-components).
