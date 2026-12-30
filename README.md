# agentree

Every branch and every coding agent gets a working setup of its own: files, packages, build cache, database and ports.
On macOS and Linux, it is usually ready in less than a second. 

```console
$ agentree new fix-login
fix-login: new branch from main (b67a6e68), ready in 0.3s
  start  npm run dev -- --strictPort --port 20010
  url    http://localhost:20010
  db     shop_84cab335 (copy of shop)
/home/me/src/shop-1
```

`git worktree add` only gives you the files that git tracks. What makes a checkout usable is either missing
(`node_modules`, `.venv`, `target`, `.env`) or shared with everybody else (port 3000, the development database). So
every agent starts with installing and compiling, and then two of them migrate the same database.

agentree takes your main checkout, the directory that you have cloned, as the model. Whatever is installed, built and
configured there, a new checkout has as well, corrected for its own path, branch, ports and databases. Most projects
need no settings for that.

## What a checkout gets

| | |
|---|---|
| Packages | `node_modules`, `.venv`, `vendor` and so on, brought up to date if the branch has another lockfile |
| Build caches | `target`, `.next/cache`, `.turbo` and so on; a result such as `dist` only if it fits the branch |
| Settings | other files that git ignores; in `.env` files, ports, databases and paths are those of the checkout |
| Ports | ten of its own, and the commands that start your servers on them |
| Databases | a copy of each local Postgres database in `.env`, an empty one in Redis, copies of SQLite files |
| Docker Compose | a project of its own, with other names and ports, and with empty volumes |

When you give a checkout back, its databases are deleted, but its packages and caches are not: the next branch gets the
directory with them, under a new name. The [reference](docs/reference.md) has a section on each of these topics, and
[design.md](docs/design.md) explains the decisions and what did not work.

## How fast it is

Seconds until a new checkout is ready, and for the first and second use of it. MacBook Pro (M4 Pro), macOS 27, APFS;
medians of three:

| Project, and what is run in it | | Ready | First use | Second use |
|---|---|---|---|---|
| ripgrep, `cargo build` | `git worktree add` | 0.04 | 3.24 | 0.04 |
| | `agentree new` | 0.12 | 0.04 | 0.04 |
| | after `agentree rm` | 0.06 | 0.04 | 0.04 |
| Next.js app, `pnpm build` | `git worktree add`, `pnpm install` | 2.07 | 4.82 | 1.32 |
| | `agentree new` | 0.37 | 2.13 | 1.21 |
| | after `agentree rm` | 0.07 | 1.35 | 1.21 |
| Next.js monorepo, `git status` | `git worktree add` | 3.42 | 0.89 | 0.50 |
| | `agentree new` | 1.04 | 0.65 | 0.50 |
| | after `agentree rm` | 0.50 | 0.61 | 0.49 |
| fzf, `go build && go vet ./...` | `git worktree add` | 0.04 | 1.01 | 0.24 |
| | `agentree new` | 0.06 | 1.03 | 0.23 |
| | after `agentree rm` | 0.06 | 1.03 | 0.23 |
| | the same with `reuse-paths = true` | 0.05 | 0.33 | 0.23 |

"After `agentree rm`" is a new branch that gets the directory of an earlier one. Go's cache depends on the path of a
directory, so a new checkout gains nothing there. In a Linux container, ripgrep is ready in 0.08 s on ext4 and in 0.03 s
on Btrfs and XFS, and the first `cargo build` takes 0.02 s instead of 3.4 s.

A checkout takes little space, because the file system shares every block that is not changed. Measured on a separate
APFS volume:

| Main checkout | Size | Each further checkout |
|---|---|---|
| ripgrep with its build cache | 364 MB | 1.5 MB |
| Next.js app with `node_modules` | 552 MB | 9.6 MB |
| Next.js monorepo without packages, 56,400 files and directories | 332 MB | 24 MB |

The benchmark is part of the tests, so you can run it on a repository of your own: see [tests/speed.rs](tests/speed.rs).

## Install

On macOS and Linux, these commands put the program into `~/.local/bin`, which has to be in your `PATH`:

```sh
mkdir -p ~/.local/bin
curl -fsSL "https://github.com/YueMiyuki/agentree/releases/latest/download/agentree-$(uname -s)-$(uname -m).tar.gz" |
  tar xz -C ~/.local/bin agentree
```

On Windows, unpack `agentree.exe` from the file for [x86-64](https://github.com/YueMiyuki/agentree/releases/latest/download/agentree-Windows-x86_64.zip)
or [ARM](https://github.com/YueMiyuki/agentree/releases/latest/download/agentree-Windows-arm64.zip) into a directory in your `PATH`.

With Rust 1.93 or later, you can also build it yourself:

```sh
cargo install --locked --git https://github.com/YueMiyuki/agentree
```

Do not leave out the address: `agentree` on crates.io is a different program. This one needs git to run. There is no
daemon and nothing else to set up.

## Use it by hand

Start with a main checkout that works: its packages are installed, and its database server runs.

```sh
agentree run fix-login                  # a shell in the checkout of the branch, which is made if it does not exist
agentree run --rm fix-login -- claude   # an agent or another command; when it ends, the checkout is given back
cd "$(agentree new fix-login)"          # new only makes the checkout and prints its path
agentree url fix-login                  # the address of its server
```

A branch keeps its checkout until you give it back: asking for the same branch again brings you to the same place.

```console
$ agentree ls
BRANCH     STATE  URL                     PATH
fix-login  clean  http://localhost:20010  /home/me/src/shop-1

$ agentree rm fix-login
fix-login: given back, branch kept
  db     shop_84cab335 is deleted with everything in it
         if one cannot be deleted, agentree ls says why
```

Start servers with the command in the line `start`, because many of them do not read their port from `.env`; [ports and
servers](docs/reference.md#ports-and-servers) has other ways. Other programs need not know anything about agentree: they
find ports and databases in the `.env` files of the checkout.

## Use it with coding agents

Claude Code: run `agentree init` once in the repository, or `agentree init --global` for all of them. After that,
`claude --worktree`, subagents with `isolation: worktree` and background sessions work in checkouts of agentree. Each
agent is told its ports, its databases and how to start the servers. The checkout of a subagent that has changed nothing
is given back some minutes after its end.

Git 2.54 can lose commits if several agents commit at the same time. Use git 2.55 or later, or run
`git config --global maintenance.autoDetach false`.

Other tools make their worktrees themselves and then run a command that you choose. Let them run `agentree adopt` there:

| Tool | File | Entry |
|---|---|---|
| Codex app | `.codex/environments/environment.toml` | `script = "agentree adopt"` below `[setup]` |
| Cursor, Grok Build | `.cursor/worktrees.json` | `{"setup-worktree": ["agentree adopt"]}` |
| VS Code | `.vscode/tasks.json` | a task with `"type": "shell"`, `"runOptions": {"runOn": "worktreeCreated"}` |
| Zed | `.zed/tasks.json` | a task with `"hooks": ["create_worktree"]` |
| any other | | start the agent with `agentree run --rm <branch> -- <agent>` |

The tasks of VS Code and Zed have `"command": "agentree adopt"`. The file of the Codex app begins with `version = 1` and
`name = "agentree"`.

## What is kept and what is deleted

- [`agentree rm`](docs/reference.md#what-agentree-rm-deletes) keeps your work. A checkout with uncommitted changes stays
  as it is for 30 days, and `agentree new <branch>` brings it back. From any other, new and changed files that git
  ignores are moved to `.git/agentree/kept` for 30 days, except what a tool can make again, such as packages and build
  results. Commits without a branch get a name below `refs/agentree`.
- Copies of databases are deleted with the checkout, with everything in them, also one that you have made anew under the
  same name. So are the volumes of its Docker Compose project. The originals stay.
- If somebody works in a checkout, `agentree rm` refuses. With `--force`, only the branch becomes free, and the checkout
  stays as it is for 30 days.
- `agentree rm --purge` deletes a checkout at once, also with uncommitted work in it.
- The files of the main checkout are only read, except by `agentree init`. agentree can be interrupted at any time. The
  next command clears up.

## Limits

- agentree separates checkouts, but it does not lock agents in. A program with your rights can leave its checkout. Use
  the sandbox of your agent for that. In the sandbox of Claude Code, agentree runs no code of the repository, and says
  what is left to do.
- `docker compose -f <file> down -v` in a checkout can delete the data of the main checkout if the file gives a volume
  a fixed name. `agentree new` warns you, and the
  [reference](docs/reference.md#docker-compose--f-and-volumes-with-a-fixed-name) says how to change that file.
- Databases other than Postgres, Redis and SQLite are shared by all checkouts, unless `agentree.toml` has two commands
  for them or gives each checkout a server of its own.
- `git stash` has one list for all checkouts, so commit instead.
- Copying is only free where the file system can share blocks: APFS, Btrfs, XFS, ReFS. On ext4 and NTFS, a copy takes
  time and space, except for packages that pnpm, Bun or uv share between projects anyway.
- The first build at a new path is slower with Go, Gradle, Xcode, CMake and Bazel: their caches depend on it.
  `reuse-paths = true` avoids that for checkouts that were used before.

## Settings

Most projects need none. [docs/agentree.example.toml](docs/agentree.example.toml) shows all of them: commands that run
in every new checkout, files that must not be copied, servers and databases that agentree cannot find by itself. They
are only read from the main checkout, so a branch cannot bring its own.

## Development

```sh
cargo test                                # needs git, and uses cargo itself for some tests
cargo clippy --all-targets -- -D warnings
cargo test --test services -- --ignored   # needs Docker, Postgres and Redis: tests/services.rs says how
```

## License

Licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), at your
option.

Unless you explicitly state otherwise, any contribution that you intentionally submit for inclusion in this work, as
defined in the Apache-2.0 license, is dual licensed as above, without any additional terms or conditions.
