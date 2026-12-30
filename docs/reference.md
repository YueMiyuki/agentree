# agentree reference

How agentree behaves, topic by topic. The [README](../README.md) shows how to start, [design.md](design.md) says why,
and [agentree.example.toml](agentree.example.toml) shows every setting.

The main checkout is the directory that you have cloned. A checkout is a directory that agentree has made for a branch,
with everything that it needs from the main checkout. A worktree is one that git itself or another tool has made. You
give a checkout back with `agentree rm`, and then another branch can have it.

## Commands

| Command | What it does |
|---|---|
| `agentree new <branch>` | makes the checkout of a branch, or finds it again, and prints its path |
| `agentree run <branch> [-- <command>...]` | does the same, then runs the command there, or a shell if there is none |
| `agentree ls` | lists the checkouts with state, address and path |
| `agentree rm <branch>...` | [gives checkouts back](#what-agentree-rm-deletes) |
| `agentree url [<branch>]` | prints the address of the server in a checkout, or of the first if there are several |
| `agentree env` | prints the [variables](#variables-and-direnv) of the checkout that you are in |
| `agentree adopt [<path>]` | [updates a checkout](#updating-a-checkout), or prepares a worktree of another tool |
| `agentree init` | lets [Claude Code](#claude-code) use agentree |

If the branch does not exist, `new` and `run` make it. It starts at the commit that is checked out where you are,
without uncommitted changes. If only a remote has the branch, the new one starts there and tracks it. Run `git fetch`
first, because agentree does not. If you fetch a branch of that name later, a note says how to get its commits. In place
of a branch, you can give the name of a checkout, such as `shop-2`.

With `--from <commit>`, a new branch starts at another commit, tag or branch. If several remotes have the branch, choose
one with `--from upstream/fix-login` or with `git config checkout.defaultRemote upstream`. `--fresh` makes a new
directory instead of taking one that was given back. `agentree new --detach v1.2` checks out a commit or tag without a
branch. `agentree run --rm` gives the checkout back when the command has ended.

## Output and exit codes

```console
$ agentree new fix-login
fix-login: new branch from main (def82bf5), ready in 1.9s
  start  npm run dev -- --strictPort --port 20010
  url    http://localhost:20010
  db     shop_8cf30ca5 (copy of shop)
  db     Redis database 15 (empty, instead of 0)
/home/me/src/shop-1
```

| Line | Meaning |
|---|---|
| `start`, `url` | commands that start servers on ports of this checkout, and the address of the first |
| `port` | a port that has a name in `[ports]`, with its variable |
| `ports` | the ten ports of the checkout, if there is no `start` |
| `db` | a database that belongs to this checkout |
| `note` | something that you may not expect; `agentree adopt` in the checkout prints it again |
| `failed` | a step that went wrong; `agentree new <branch>` tries it again |

Only the path goes to the standard output, so `cd "$(agentree new fix-login)"` works. The exit code is 0 if it worked, 1
if not, 2 if the command line is wrong, and 3 if `new` or `adopt` has prepared a checkout that you can use, but a step
has failed. `agentree run` starts its command even then, and has the exit code of that command.

With `--json`, `new` and `adopt` print an object, and `ls` a list of them. `problems` has the lines `failed`, `branch`
is null without a branch, and the `source` of a database is null if the project has made it. `state` is `ready`, `kept`,
`free` (it waits for a branch), `changing` (it is being prepared), `interrupted` or `missing`.

## What agentree rm deletes

What `agentree rm` does depends on uncommitted work: a changed or new file, an unfinished merge or rebase, a stash in a
[submodule](#git-stash-hooks-submodules), or commits there that agentree cannot save.

| | Without uncommitted work | With uncommitted work |
|---|---|---|
| directory | goes to the next branch, or is deleted after 14 days | is kept for 30 days after the last change |
| branch | stays; a new one that never had a commit of its own is deleted | stays |
| commits without a branch | get a name below `refs/agentree` | get a name below `refs/agentree` |
| new and changed ignored files | are moved to `.git/agentree/kept` for 30 days | stay in it |
| databases | are deleted with everything in them | stay as long as the directory |
| containers of its Compose project | are deleted with their volumes | are stopped; volumes stay with the directory |

- Uncommitted work comes back with `agentree new <branch>`.
- `agentree rm` and the next `agentree new` of the branch say where ignored files are. Of an `.env` file, copy only your
  own lines: the databases that it names are deleted.
- `git for-each-ref refs/agentree` lists commits without a branch, and `git reflog show <branch>` those that somebody
  has taken back, for example with `git reset --hard`. `git branch <name> <commit>` gives one a branch.
- Nothing brings back a database or a volume, so save what you need before. `agentree rm` names them, but volumes only
  if they have a name and Docker runs on this machine.

Ignored files that a tool can make again are not kept, and no message says so: packages, caches, build results and logs.
agentree goes by their names, so your own files are lost if they are in a directory such as `.cache` or `test-results`,
or in an ignored `build`, `coverage`, `dist`, `out`, `public` or `target` beside a file such as `package.json`,
`Cargo.toml` or `Makefile`. An ignored `lib` only counts as a build result if `package.json` names it and a `src` is
beside it. Compiled programs are not kept if the main checkout has one in the same place. Changes in packages are lost,
too, except in a clone, as in `.venv/src`.

`agentree rm --purge` deletes a checkout with its files, databases and containers, also one that was kept. Commits stay.
If it cannot save those in a submodule, it says why and deletes nothing, unless the checkout was given back before.
`agentree rm --purge shop-2 shop-5` deletes unused checkouts; `agentree ls` says which there are.

Files, databases and containers are deleted in the background, some seconds later. If that fails, `agentree ls` says
why, and each `new`, `run`, `adopt` or `rm` of the next 14 days tries it again. They also delete what is due.

## When a checkout is in use

`agentree rm` refuses if a coding agent works in the checkout, if somebody has started a program there in a terminal or
with `agentree run`, or if it does not know a program. It also refuses if a container has files of the checkout and does
not belong to its Compose project. The message says who it is: `feat-i is in use by sleep (pid 92220)`. End that
program and try again, or use one of these:

- `agentree rm --force` ends nothing. The branch is free, and the checkout is kept for 30 days as it is. If nobody works
  there, it is like `agentree rm`.
- `agentree rm --purge --force` deletes the checkout while somebody works in it, together with commits in submodules
  that it cannot save.

What an agent has left running is no reason to refuse if it is a server on a port of the checkout, a development server,
a file watcher, a language server or a daemon: `agentree rm` ends and names it. A server has ten seconds to save its
data. If it needs longer, `agentree rm` fails and leaves the checkout as it is; call it again. Shells at their prompt,
windows of editors, and the terminal or agent in which you call `agentree rm` do not count. `agentree ls` names the
programs in a checkout, as in `clean, node runs there`, but no containers.

## Many agents at once

Give each agent a branch and a checkout of its own: `agentree run --rm fix-login -- claude`. With `--rm`, the checkout
is given back when the agent ends, and uncommitted work is kept for 30 days. All projects on a machine together have
ports for almost 1000 checkouts, and a [Redis server](#redis-sqlite-mysql-and-others) has 16 databases. Git 2.54 [can
lose commits](#git-stash-hooks-submodules).

Agents can make checkouts, too. If there are more than 16, or than `slots` in `agentree.toml`, agentree gives back the
oldest ones that an agent has made, if this agent has ended and nothing there is uncommitted. Their databases are
deleted. Two kinds stay until there are more than twice as many: those with a Postgres database to which something was
written, for example by tests, and for 14 days those of Claude Code sessions, so that you can resume the session.
Checkouts that you have made in a terminal always stay.

## Where checkouts are

Checkouts are beside the main checkout and have its name with a number: `shop-1`, `shop-2`. No number is used twice. For
another branch, the directory gets a new name, so an old path never leads to other work. Two settings change that:

- `dir = "../shop-checkouts"`: new checkouts are made there, as seen from the main checkout. If it is inside, agentree
  hides it from git. On another volume, files are copied in full. Set it if you may not write beside the main checkout.
- `reuse-paths = true`: a directory keeps its name for the next branch, so the caches of Go, Gradle, Xcode, Bazel and
  CMake stay valid. An agent session that you resume later can find another branch there.

## Updating a checkout

`agentree new` and `agentree run` find a checkout again as it is. They only prepare it again if a step has failed, or if
`agentree.toml`, a Compose file or a tracked `.env` file has changed. `agentree adopt` in the checkout always does that:

| What has changed | What to do |
|---|---|
| the lockfile, by a merge or a pull | install the packages as usual, or run `agentree adopt` |
| `agentree.toml` | run `agentree new <branch>`; it replaces ports and databases in `.env`, and ignores `skip` and `share` |
| Compose files | run `agentree new <branch>` |
| `.env` or another ignored file | copy the line or file, then run `agentree adopt`; it replaces ports and databases |
| an `.env` file that git tracks | run `agentree new <branch>`, which finds new ports and databases in it |
| data in the main checkout | get a fresh copy: [Postgres](#postgres), [SQLite](#redis-sqlite-mysql-and-others) |
| the branch or tag that you have checked out with `--detach` | run that again; the earlier checkout is given back |

## agentree.toml

Settings are in the file `agentree.toml` at the top of the main checkout. Git need not track it, and that of a branch
does not count.

`setup = ["pnpm db:migrate"]` runs commands at the top of each checkout when its files, packages, ports and databases
are in place, with `sh` or, on Windows, `cmd`. If one fails, the others wait, and `agentree new <branch>` goes on with
the one that has failed, so each must be able to run twice. If you add or change a command, checkouts that exist run it
as well. Those that have already run there are not repeated.

## Files that git ignores

A checkout gets a copy of everything that git ignores in the main checkout, such as settings, keys, data, packages and
caches. A later change on one side does not reach the other. On APFS, Btrfs and XFS, unchanged files take no space of
their own. Uncommitted changes, and new files that git does not ignore, do not come along. Some ignored files are left
out as well. A note names those that you may miss, such as a key that this branch does not ignore.

| In `[files]` | Effect |
|---|---|
| `skip = ["data/raw"]` | is not copied |
| `share = ["models"]` | becomes a link to the main checkout, so a change reaches all checkouts |
| `cache = [".mytool"]` | is a cache: it stays for the next branch, and `agentree rm` does not keep it for you |

`skip` and `share` take paths from the top of the project, `cache` takes names or the ends of paths, all without
wildcards. Packages are never shared. If the main checkout has a file `.worktreeinclude`, only ignored files that it
lists are copied, in the notation of `.gitignore`, and nothing tells you what was left out. Packages, caches and build
results come along anyway.

A link that leads out of the project stays a link, so all checkouts change the same data. In text files, the path of the
main checkout is replaced by that of the checkout. In some cases that goes wrong without a message: files in UTF-16, and
those of more than 4 MB without the path in the first 64 KB, still lead to the main checkout. A value that PHP has
serialized, as in a dump of WordPress, has the wrong length. Name such files under `skip`.

## Packages

`node_modules`, `.venv`, `vendor` and the like are copied from the main checkout. If the branch has another lockfile, or
if the packages of the main checkout are older than its lockfile, the package manager brings the copy up to date. The
nearest lockfile that git tracks counts, together with patches and with settings beside it such as `.npmrc`.

| Lockfile | Command |
|---|---|
| `pnpm-lock.yaml` | `pnpm install --frozen-lockfile --prefer-offline --config.confirmModulesPurge=false` |
| `bun.lock`, `bun.lockb` | `bun install --frozen-lockfile` |
| `yarn.lock` | `yarn install --frozen-lockfile`, or `yarn install --immutable` if there is a `.yarnrc.yml` |
| `package-lock.json`, `npm-shrinkwrap.json` | `npm install --no-audit --no-fund --prefer-offline` |
| `uv.lock`, `pdm.lock` | `uv sync --frozen --inexact`, `pdm sync` |
| `poetry.lock`, `Pipfile.lock` | `poetry install --no-interaction`, `pipenv sync --dev` |
| `composer.lock`, `.terraform.lock.hcl` | `composer install --no-interaction`, `terraform init -input=false` |
| `Gemfile.lock` | `bundle install`, if the gems are in `vendor/bundle` and `.gitignore` names that directory |
| `mix.lock`, `pubspec.lock`, `Podfile.lock` | `mix deps.get`, `dart pub get`, `pod install` |

With a `requirements.txt`, without a tracked lockfile, or if git tracks some of the packages, nothing is installed. If
the branch needs other packages, a note says so. Without a message, packages can be missing if the main checkout has
none, if a merge has brought another lockfile into the checkout, or if you have put them into `node_modules` by hand.

If the branch uses another package manager than the main checkout, `node_modules` is installed from nothing. A `.venv`
is not: what the other one has installed there stays beside the packages of the branch. Several installations with
Yarn 1 wait for each other, because they would damage their common cache. Code that maturin or another installer has
compiled into `.venv` stays that of the main checkout; if the branch has other Rust or C sources, a note names the
module, and you build it again.

## Build caches and build results

Caches come along, because their tools check what they take from them. A build result such as `dist` only comes along if
it fits the branch: the branch has the same files as the main checkout, nothing is changed or new, and the result is
newer than all of them. In npm, Yarn, Bun and pnpm workspaces, files of another package count only if this one depends
on it. Otherwise a note names the result, and you build it in the checkout. If you have just built it in the main
checkout, run `git status` there, and commit or remove what it shows. A result is also left out if it contains a local
address whose port is another one in the checkout, such as `localhost:4000`, also if your code has it as a default.

| Tool | What a checkout gets |
|---|---|
| Cargo | `target`; crates that contain the path are compiled again; `cargo build` brings back `target/debug/shop` |
| Next.js | `.next/cache` without webpack's part and answers of `fetch`; the rest of `.next` is a build result |
| TypeScript | `*.tsbuildinfo`, but only together with the compiled files |
| Turborepo | the cache of the main checkout, or an empty one if `.env` files differ that `turbo.json` does not name |
| Nx | the cache of the main checkout; with other `.env` files, `agentree run` and `env` give it an empty one |
| Gradle, Maven | `build` and `.gradle` without the configuration cache; `target` is a build result |
| CMake, Meson, Swift, Xcode, .NET, Bazel, Vite, tools with a cache in `node_modules/.cache` | nothing |

Gradle runs all tasks again at a new path. `org.gradle.caching=true` in `gradle.properties` lets it use its own cache.

A checkout can still get something outdated without a note:

- results in directories with other names, such as `public/assets` or `dist-cjs`, programs in `bin/`, WebAssembly, and
  anything in a directory that git ignores as a whole; name them under `skip` in `[files]`
- results of a package that uses files of another one without naming it in `package.json`, or of a build that is running
- what plain `nx build`, without `agentree run`, takes from the cache, if `.env` files differ

## .env files

`.env` files that git ignores are copied, and only values that lead to the main checkout are replaced:

| In the main checkout | In the checkout |
|---|---|
| `API_PORT=4000`, `API_URL=http://localhost:4000` | `API_PORT=20011`, `API_URL=http://localhost:20011` |
| `DATABASE_URL=postgres://me@localhost:5432/shop` | `DATABASE_URL=postgres://me@localhost:5432/shop_8cf30ca5` |
| `REDIS_URL=redis://localhost:6379/0` | `REDIS_URL=redis://localhost:6379/15` |
| `UPLOADS=/home/me/src/shop/uploads` | `UPLOADS=/home/me/src/shop-1/uploads` |

That goes for `.env`, `.env.*`, `*.env`, `.envrc`, `.flaskenv` and `.dev.vars` in every directory, but not for names
with `example`, `sample`, `template`, `dist`, `defaults` or `schema`. If you correct a password or add a variable in the
main checkout, copy the line into the checkouts that exist, and run `agentree adopt` there.

A file that git tracks stays as it is, and a note says so. `agentree run` and `agentree env` still give programs the
right values, but programs that you start in any other way use the ports and databases of the main checkout. In these
cases, all programs do that. A note tells you, except in the first two:

- encrypted values, and an `.env` file in a directory that git ignores as a whole, as in `private/`
- an address with a name of your own, such as `http://shop.test:3000`; write `shop.localhost` instead
- variables that only the branch has in a tracked file; set them in `[env]` of `agentree.toml`
- a database that is named only in the settings of a framework, such as `config/database.yml` or `settings.py`; let the
  framework read it from a variable in an `.env` file that git ignores
- a database in a connection string without `://`, such as `user=postgres dbname=shop`; write it as `postgres://…`
- a variable that has one value in `.env` and another one in a tracked file, such as `DATABASE_URL` in `.env.test`: the
  tests of all checkouts then use one database, unless you name it in an `.env.test.local` that git ignores

## Variables and direnv

`agentree run` gives its command these variables and those of `[env]` in `agentree.toml`, with the ports and databases
of the checkout. It does not set what is in `.env` files that git ignores, because programs read those themselves.

| Variable | Value |
|---|---|
| `PORT` | the port of the server, if the project starts only one program for development |
| `AGENTREE_PORT`, `AGENTREE_PORT_API` | the first of the ten ports of the checkout; the port for `api` in `[ports]` |
| `AGENTREE_SUFFIX`, `AGENTREE_MAIN` | the end of the names of its databases; the path of the main checkout |
| `AGENTREE_DIFF` | the values from before, to take all this back; they are encoded, but not encrypted |

In a shell that is open already, `eval "$(agentree env)"` sets them for sh, bash and zsh, `agentree env --fish | source`
for fish, and `agentree env --powershell | Out-String | Invoke-Expression` for PowerShell. Outside of a checkout, the
same line takes them back. It can stand in the settings of your shell and, for direnv, at the end of `.envrc`. An editor
that you start from its menu does not have these variables.

Your shell may have variables of its own. This is what `agentree run` and `agentree env` do with them:

- One that leads to a port, a database or a path of the main checkout leads to that of this checkout instead. If only
  another checkout has such a server or database, the variable is left out, and `agentree run` names it.
- One that the shell has loaded from the `.env` file of the main checkout is left out if this checkout's file has
  another value, so that programs read it there. A program that does not read `.env` files gets no value then.
- `COMPOSE_FILE`, `CARGO_TARGET_DIR` and others that lead Compose or Cargo to another place are corrected or left out.
- All others stay. So `DATABASE_URL=postgres://localhost/ci agentree run fix-login -- npm test` uses that database.
- Those in the table are always those of the checkout. To set one, or one that was left out, all the same:
  `agentree run fix-login -- env PORT=1234 npm test`.

## Ports and servers

A checkout has ten ports between 20010 and 29999 that no other checkout on this machine has. They take the place of the
ports of your own servers. agentree finds these in `.env` files and in the scripts of `package.json` (`dev`, `start:dev`
or `develop`, otherwise `serve` or `start`), also in directories such as `apps/web`. It knows Django and Rails if
`manage.py` or `bin/rails` is at the top.

Start a server with the command in the line `start`; in a monorepo, each server has one. Many programs, such as Vite, do
not read their port from a variable, so plain `npm run dev` or `turbo dev` takes the usual ports. To start servers in
your own way, let each of them read its port from an `.env` file: `WEB_PORT=5173` is `WEB_PORT=20010` in the checkout.

There is no line `start` for a server that is your own code, such as `node server.js` or `cargo run`, or for a script
that starts several programs. If it is the only server and takes its port from `PORT`,
`agentree run <branch> -- npm run dev` is enough. Otherwise write the port of each server below `[ports]` in
`agentree.toml`, for example `api = 8000`, with another number for each. A note names scripts that need this if they run
Node or several programs, but not others, such as `cargo run`. Every checkout has a port of its own for each server, in
the variable `AGENTREE_PORT_API` and wherever `.env` files mention `localhost:8000`. Let the server listen on that port,
or on 8000 if the variable is not set. Turborepo only passes it on if `turbo.json` names it in `globalPassThroughEnv`.

- Addresses in your code are not replaced. A note names those in the settings of tools such as Vite and Playwright.
  `10.0.2.2`, by which an Android emulator reaches this machine, counts like `localhost`.
- If agentree does not know whether a server in an `.env` file is yours, all checkouts share it, and a note says so. No
  note comes for variables such as `S3_PORT` and `CACHE_PORT`, or for the usual ports of tools such as Mailpit. If one
  of these is your own server, write it below `[ports]`.

## Docker Compose

`docker compose up` in a checkout starts a project of its own, with other names, ports and networks, and with empty
volumes, also in place of external ones and those with a fixed name. agentree writes `compose.override.yml` for that, or
a file in git's directory to which `COMPOSE_FILE` in `.env` leads. This needs Docker Compose 2.24.4 or later. Files with
`prod`, `production`, `staging` or `deploy` in their names stay as they are, unless `COMPOSE_FILE` names them.

Programs outside of containers go on using the services of the main checkout to which `.env` files lead. In Postgres and
Redis, each checkout has [a database](#postgres) of its own there. So start the server in the main checkout before you
make checkouts, and do not start it in a checkout. All other services are shared by all checkouts. To give each checkout
a service of its own, write its port below `[ports]` in `agentree.toml`, such as `db = 5432`. A database is empty at
first, so let `setup` start and fill it: `setup = ["docker compose up -d --wait db", "pnpm db:migrate"]`.

Containers reach the services of their own checkout, by the port inside the container: `http://api:8000`, not
`http://api:${API_PORT}`. If one of them depends on `db`, Compose starts an empty `db` for the checkout. To let a
container use the copy of your data, name the server `host.docker.internal` in an `.env` file:
`postgres://me@host.docker.internal:5432/shop`. With Docker Engine on Linux, the service needs
`extra_hosts: ["host.docker.internal:host-gateway"]`. A script that names a container, such as `docker exec shop-db`,
reaches the one of the main checkout. A directory outside of the project, such as `../uploads`, can be shared.

### docker compose -f, and volumes with a fixed name

A command with `-f`, also in a Makefile, does not read agentree's file. Ports and names that are written in the Compose
file are then those of the main checkout. So if it has a volume with a line such as `name: shop-data`,
`docker compose -f compose.yaml down -v` in a checkout deletes the data of the main checkout. A note warns you.

- Leave out `-f`. In a checkout, plain `docker compose up` at the top also works if the only file is one such as
  `docker-compose.dev.yml`.
- If `-f` has to stay, use variables in the Compose file: `name: ${COMPOSE_PROJECT_NAME}-data` for the volume,
  `container_name: ${COMPOSE_PROJECT_NAME}-db`, and `"${DB_PORT}:5432"` for the port, with `DB_PORT=5432` in `.env` and
  `db = 5432` below `[ports]` in `agentree.toml`.
- If the volume of the main checkout gets another name by that, copy its data while no container uses it:
  `docker run --rm -v shop-data:/from -v new-data:/to alpine:3 cp -a /from/. /to`.
- With `--env-file` besides `-f`, or with `-p`, a command can mean the project of the main checkout, with all its
  volumes. Add `--env-file .env` after the other one, and leave out `-p`.

## Postgres

For every database on this machine to which `.env` files lead, also in a container, a checkout gets a copy on the same
server, such as `shop_8cf30ca5`, with the same owner and rights. The server has to run at that time. `agentree rm`
deletes the copy, never the original. For a fresh copy, delete the old one, for example with `dropdb shop_8cf30ca5`, and
run `agentree adopt` in the checkout.

While a program uses the original, agentree copies a snapshot of it, `shop_agentree`, which stays on the server. If it
is larger than 64 MB, it can be older than the original, and a note says how old. To get a new one, delete it.

- If a database does not exist yet, such as one that tests make, `.env` files in the checkout get a name for it, such as
  `shop_test_8cf30ca5`. When the project has made it, it belongs to the checkout, and `agentree rm` deletes it, too. A
  database with any other name, such as `test_shop_8cf30ca5`, stays on the server until you delete it.
- If a copy fails, a line `failed` says why, and the checkout has no database until `agentree new <branch>` has made it.
  If the address or password was wrong, correct it in the `.env` file of the checkout as well. The same helps if the
  server gets another port later: the checkout keeps its copy.
- If `.env.test` only names another port or database for the server in `.env`, and there is no such database yet, tests
  in all checkouts will use the same one, and no message says so. Run `agentree adopt` when it is there.
- A database on another machine is shared, and a note says so, as is that of `prisma dev`, whose server has only one.
  Through a tunnel or PgBouncer, agentree only makes a copy with `trusted-ports = [6432]` in `agentree.toml`.

## Redis, SQLite, MySQL and others

Redis: a checkout gets an empty database of the same server, by another number. If the server does not run at that time,
or if all 16 are taken, a line `failed` says so, and programs in the checkout use the data of the main checkout. Start
the server, or give back another checkout, and run `agentree new <branch>` again. `redis-server --databases 64` gives
you more. `PUBLISH` reaches all checkouts, and `FLUSHALL` empties the databases of all, also of the main checkout.

SQLite: files that git ignores are copied, whatever their names. If a program writes to one for more than five seconds,
a line `failed` says so, and the next `agentree new <branch>` copies it. `agentree adopt` does not copy it again. For
fresh data, run `sqlite3 ../shop/dev.sqlite ".backup dev.sqlite"` in the checkout.

All others, such as MySQL, MongoDB, Elasticsearch and Kafka, are shared by all checkouts, and a note names those to
which `.env` files lead. Give each checkout [its own server](#docker-compose), or name the database in `[[database]]`
with two commands, as in [agentree.example.toml](agentree.example.toml).

## Git: stash, hooks, submodules

With git 2.54, commits can get lost if several checkouts commit at the same time, with messages such as
`fatal: could not parse HEAD`. Use git 2.55 or later, or run `git config --global maintenance.autoDetach false`.

- `git stash` has one list for all checkouts. Commit instead.
- Hooks in `.git/hooks` count for all checkouts; those that git tracks, as with Husky, are those of the branch.
- Submodules are copied from the main checkout, each at the commit that the branch wants, without a branch.
- `agentree rm` saves commits in submodules that nobody has pushed to `origin`, and names them: they are in the same
  submodule of the main checkout, below `refs/agentree`. If the main checkout does not have the submodule, they are in
  `.git/modules`. If agentree cannot save them, it says why and keeps the checkout.
- In a bare repository, the worktree that has the default branch at first is the main checkout, and stays it. Or name
  another one: `git config agentree.main <path>`.

## Claude Code

After `agentree init`, `claude --worktree` and subagents with `isolation: worktree` work in checkouts. The command
writes hooks to `.claude/settings.local.json`, or with `--global` for all projects to `~/.claude/settings.json`.
`--remove` takes them out. The agents are told their ports, databases and start commands. Their commands in Bash have
the [variables](#variables-and-direnv) of the checkout; for PowerShell, they are told how to get them.

A new branch starts at the default branch of `origin`, fetched if that is more than a day old. Without a remote, or with
`"worktree": {"baseRef": "head"}` in the settings of Claude Code, it starts at the commit that is checked out.
`claude --worktree "#12"` gets pull request 12.

- If you leave `claude --worktree` and it removes the worktree, the checkout is given back as with
  [`agentree rm`](#what-agentree-rm-deletes), so uncommitted work is kept for 30 days. Servers of this session end. If
  another program runs there, or on Windows a server of your own, Claude Code says that it could not remove it.
- If you resume a session whose checkout was given back, Claude Code works in the main checkout, and the agent is told
  to run `agentree new <branch>`. It is better to start it with `claude --worktree <branch> --resume <id>`.
- The checkout of a subagent that has changed nothing is given back ten minutes after its end, with the next
  `agentree new`, `run`, `adopt` or `rm`. It stays as long as other subagents work that it has started and, if it ran in
  the background, as long as its commands and servers run. One with changes stays until you give it back or, if all is
  committed, until there are more checkouts than [`slots`](#many-agents-at-once).
- If you stop a subagent, or if it ends with an API error, its checkout counts as in use until the session ends.
  `agentree rm --force <branch>` gives it back.
- In Claude Code's sandbox, agentree runs no code of the project. Lines `failed` name what is left to the agent.
  Subagents can only write there if `agentree.toml` has `dir = ".claude/worktrees"`.

## Other agents and editors

`agentree run --rm fix-login -- codex` starts an agent in a checkout, with its [variables](#variables-and-direnv). Tell
the agent that `agentree new fix-login` prints the start commands, ports and databases. agentree knows aider, amp,
claude, codex, copilot, cursor-agent, gemini, goose, opencode and qwen. Any other counts as a program of yours.

If a tool makes its worktrees itself, let it run `agentree adopt` in them; the [README](../README.md) says where. The
worktree gets what it lacks and keeps its files, but ports and databases in its `.env` files are replaced. `agentree rm`
takes that back and deletes the databases and containers; directory and packages stay.

## Containers, network drives, Windows

- `agentree ls` says `used elsewhere` if a checkout was used in a container or on another machine. agentree cannot see
  who works there. So `agentree rm` refuses, and `agentree rm --force` keeps the checkout for 30 days.
- It says `cannot be seen from here` if the volume is not mounted, or if you are in a container that has only the
  project. The checkout stays as it is. If it is gone for good, run `agentree rm --purge shop-2`.
- If you use a project on your machine and in a container, run `agentree ls` before `git worktree prune`. Otherwise git
  can forget checkouts. `agentree new` repairs that, but nothing is staged any more, and for a submodule you have to
  delete its directory and run `git submodule update --init`.
- Databases and containers are only deleted by the system on which the checkout was made.
- On Windows, agentree passes its tests on the machines of GitHub, but nobody has used it for daily work there yet. A
  network path needs a drive letter: `net use * \\server\share`. Python environments are installed anew. End servers of
  your own, such as `node server.js`, before you call `agentree rm`.
- Windows gives a file that is overwritten with a copy the times of the original. agentree notices that for ignored
  files, but not in a clone of another repository inside of an ignored directory if nothing else has changed there.

## Moving, copying or deleting a project

- You can rename or move the project alone, or with all its checkouts in one step. If you move them one after the other,
  run `agentree ls` in between. Paths in the `.env` files of the checkouts still lead to the old place, so correct them.
- If you have moved a checkout away from the others, `agentree ls` says `directory is missing`. Run `agentree adopt` in
  it within 30 days. If you have deleted it, `agentree rm <branch>` deletes its databases as well.
- A copy of a project, also a backup that you have restored, is a project of its own. Checkouts that were copied with it
  use the ports and databases of the original until you run `agentree new <branch>` for each. Then they get new ones,
  and a note names the databases from before, which stay on the server.
- Give back all checkouts before you delete a project. Otherwise their databases, containers and volumes stay.

## What agentree reads and writes

The main checkout is only read, except by `agentree init`. In git's directory, agentree has `.git/agentree` (the list of
checkouts, and files that are kept), lines in `.git/info/exclude` (they count for the main checkout, too), and names
below `refs/agentree`. Which checkout has which ports is in `~/.local/state/agentree` or `$XDG_STATE_HOME/agentree`, on
Windows in `%USERPROFILE%\.agentree`; `AGENTREE_HOME` names another place. If that directory is lost, databases of
earlier checkouts have to be deleted by hand. `AGENTREE_TRACE=1` prints how long each step takes.
