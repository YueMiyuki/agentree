# agentree design

The reasons behind agentree: what each decision is based on, and what I tried or read about and then left. How agentree
behaves is in the [reference](reference.md). Numbers marked (m) were measured for this project, on a MacBook Pro (M4
Pro, 14 cores, macOS 27, APFS) unless the text says otherwise. What others have found has a source at the end.

The main checkout is the directory that you have cloned. A checkout is a directory that agentree has made for a branch.

## The problem

`git worktree add` is fast, but what it makes is not a working setup. Four things are missing or shared:

- Packages have to be installed again.
- The build cache is empty, so the first build or test run starts from nothing.
- Databases are shared. The migration of one branch breaks the others.
- Ports are shared. The second server does not start, or worse: it starts elsewhere, and the browser shows another
  branch.

So what counts is not how long it takes to make a directory. It is the time until the first correct build, test or page.
"Correct" matters: a setup that runs the code of another branch and reports success is worse than one that is slow.

Before designing anything, I looked at what people do today. In 4,612 setup scripts from public repositories, 68 %
install packages, 46 % copy files such as `.env`, 4 % care about ports and 2 % create a database. 76 % have nothing that
cleans up. But of 560 projects, every fourth uses a database server, and every fifth has a Compose file for development,
most of them with fixed ports. So ports and databases are not missing because nobody needs them. They are hard to write
in a shell script.

## The main checkout is the model

What a new checkout needs is already on the machine: the packages, the caches and the settings of the main checkout. So
agentree does not ask how to set up a project. It copies the setup that works, and corrects what depends on the path,
the branch, the ports or the databases. That needs no configuration and stays right when the project changes.

On APFS, Btrfs, XFS and ReFS, a copy shares its blocks with the original until one of them is changed. A `node_modules`
with 11,600 files takes 0.13 s (m) and no space.

The difficult part is what a plain copy gets wrong. Each of these was observed, and none of them reports an error:

- A copied Python environment runs the code of the original, because its files contain the absolute path (m).
- `cargo test` in a copy starts the programs of the original, even after an edit, and reports success (m).
- A project with syntax errors gets "BUILD SUCCESSFUL" from Gradle if its configuration cache was copied (before 9.8).
- `tsc -b` skips a changed file if its time is older than that of the record of the last build.
- The tests of one package pass because they run against an old `dist` of another package.

Most of the code of agentree is about these cases.

## Checkouts are passed on, paths are not

A checkout that a branch does not need any more is worth keeping: it has packages, caches and, on macOS, programs that
the system has already examined. So the next branch gets it. Then the work is as large as the difference between two
branches, not as large as the project. That also helps where the file system cannot share blocks.

But a path must never come back with another branch in it. Sessions of agents and editors refer to paths, and can go on
days later. If the path had another branch by then, the agent would commit there. So a directory gets a new name before
the next branch gets it, and no number is used twice, not even after the project was deleted and cloned again. Whoever
comes back finds nothing, which is a clear error.

A few tools have the path in the keys of their caches (Go, Gradle, Xcode, CMake, Bazel). For them there is
`reuse-paths = true`, which gives up this protection in exchange for a warm cache: `go build && go vet` of fzf takes
0.33 s instead of 1.03 s (m).

Checkouts are beside the main checkout, so that relative paths out of it lead to the same places.

## Who can tell whether a file is right?

Everything that git ignores is sorted by this question. That works without a list for each project, because the answer
depends on the kind of file:

| Kind | Who checks it | In a new checkout | For the next branch |
|---|---|---|---|
| Packages, such as `node_modules` | the package manager, by the lockfile | copied, updated | kept if they fit |
| Caches, such as `target` | the tool that wrote them, before every use | copied | kept |
| Build results, such as `dist` | nobody | copied if they fit | copied again if they fit |
| Everything else, such as `.env` | nobody | copied | copied again |

### Build results

Nobody checks a directory such as `dist` before it is used: the tests of one package run against whatever another
package was compiled to at some time. So results are only copied if they were made from exactly the files that the
branch has. Without them, the first use fails loudly, as it does after `git clone`.

What the files were when something was built is written down nowhere. But if one of them is newer than the result, it
may have been another one then. So the branch must have the same files as the main checkout, nothing there may be
changed, and the result must be newer than all of them. In workspaces, files of a package on which it does not depend do
not matter. Without workspaces, a package can use others without naming them, so all files count. The port of a server
can be part of a result, too. A page would then ask the main checkout's server, so such a result is left out.

Native modules and generated code are different. Somebody may have installed them, or no build may write them again. So
they are only left out if they were surely made from other files. If that is merely possible, a note says so.

### Times

Tools such as `make`, `cargo` and `tsc -b` compare times: a source that is newer than the result is compiled again. A
copy or a checkout by git can turn this around. So there are three rules:

1. A file that is the same in the branch as in the main checkout has the same time as there.
2. Another version of a file gets a time after that of every result, so that it is compiled again. This is the start of
   the next second, because some tools compare only whole seconds. Python and Ruby on Rails only look whether size and
   second are the same as when they compiled a file. An edit in the next second would escape them, so their files get
   the present time.
3. If something was built in a checkout already, or if another tool has made it, its files keep their times. So it gets
   no cache whose tool compares times. Of Cargo's, it gets the crates that come from elsewhere.

### Cargo

Cargo does not notice that a checkout has moved. What has the old path compiled in, such as a test that starts a program
of the project, would go on running the original and report success. So agentree makes Cargo forget exactly these
crates. It finds most of them in what the compiler has recorded. But macros can bring in a path without telling anybody,
so it searches the programs as well.

Finished programs such as `target/debug/shop` are not copied: a script that starts one does not ask Cargo whether it is
right, and Cargo puts a missing one back without compiling. The state for incremental compilation is not copied either,
because the compiler can only use it at the path where it was written.

## What a copy has to correct

- Paths in files. Virtual environments, launchers and state files contain the path of the main checkout, and copies of
  them silently run code from there. agentree finds them by reading the copied files, and rewrites them.
- Links. Those that lead into the main checkout lead into the copy instead. agentree never writes through a link.
- Git's index. git remembers inode and times of each file, so that `git status` need not read them. After a copy, the
  first `git status` of a repository with 35,900 files reads all of them, which takes 4.1 s instead of 0.5 s (m).
  agentree writes the new values into the index, but only for files that git itself would have called unchanged in the
  main checkout. Git looks at the others.
- Submodules. Git would download them again for each worktree. In a plain copy, git commands would change those of the
  main checkout. So agentree copies their git directories to the place where git expects them.
- Records of running programs, such as pid files and sockets, are left out. A server that reads the pid of the main
  checkout's server would refuse to start.

## Packages

The lockfiles that git tracks decide. If the packages of the main checkout were installed from the lockfile that the
branch has, nothing has to be installed. Otherwise the package manager updates the copy, which is much less work than
starting from nothing. So agentree uses no command that deletes everything first, as `npm ci` does.

Three cases start from nothing all the same. A package that is patched counts as installed, and another patch does not
fit it. Bun leaves packages that are not in the lockfile. And if git does not track the lockfile of the main checkout,
another package manager may have installed what is there.

Package managers that share files between projects (pnpm, Bun, uv) do so with hard links where blocks cannot be shared.
There, agentree does the same: a `node_modules` with 11,600 files on ext4 takes 21 ms and 5 MB instead of 65 ms and
392 MB (m, Linux). No other file is shared, because an edit in one checkout would appear in all others.

## Ports

The ten ports of a checkout are between 20010 and 29999. These are below the ports that operating systems hand out by
themselves and below those of Kubernetes, and browsers refuse none of them. Ten are enough for 98 % of the projects that
I looked at. All repositories of a user share one register: a directory with one file for each block of ports, which
names its owner.

A port that is only probably free is a trap. On macOS and Windows, two programs can listen on the same port with
different addresses, and which one the browser gets is a matter of luck. So a block is taken only if every port in it
can be opened on all addresses, IPv4 and IPv6.

The harder question is how a server learns its port. Most servers do not read it from `.env` files, and many ignore the
variable `PORT`. What works for nearly all of them is a flag. So agentree reads the scripts of the project and prints
the command with the right flag, such as `npm run dev -- --strictPort --port 20010`. `PORT` is only set for a single
server: with one value for several, only the first would start.

## Settings

In copied `.env` files, only those values are replaced that a checkout must have for itself: paths, databases and the
ports of the project's servers. Every other byte stays. The port of a mail catcher or an object store that all checkouts
share must not change, so a port is only replaced if a start script, a Compose file or a variable such as `PORT` says
that it belongs to the project.

Changing files is better than setting variables, because a variable only exists in the shell that has it. A server that
an editor starts reads the file. But a file that git tracks is part of the project's history, so it stays as it is. A
variable takes precedence over every file, so `agentree run` and `agentree env` set the values that would be wrong
there.

A shell can have variables that lead to another checkout, because it has loaded the settings there or because somebody
has activated a Python environment. Programs prefer variables to what they find in files, so they would work on that
code and that database. This is why `agentree run` corrects variables that it did not set itself.

## Databases

A checkout gets a database of its own on the server that is already running. A server for each checkout would separate
more, but it takes memory and has to be started and stopped. One more database costs nothing while nobody uses it.

- Postgres: the server copies the database. That takes 0.16 to 0.22 s for 905 MB if the server shares blocks (version 18
  or later, on a file system that can), and 1.0 to 2.3 s otherwise (m). It refuses while anybody is connected to the
  original, which is the normal case while the main checkout's server runs. agentree does not disconnect anybody. It
  makes a snapshot with `pg_dump` and `psql`, and copies that. Without a snapshot, it needs neither of them, because it
  speaks the protocol itself.
- Redis: a number of its own. That is enough for queues, caches and sessions. The highest free number is taken, because
  projects choose low ones. If none is free, that counts as a failed step, although programs would run: they would
  change the jobs and sessions of the main checkout.
- SQLite: the file is copied under the locks that SQLite itself uses, so that no transaction is half done in the copy.
  Its log is copied with it, never alone: beside another database, SQLite would write the log into that.
- Others: two commands in `agentree.toml`, one that makes a copy and one that deletes it.

An address such as `localhost:5432` can be the near end of a tunnel to a production server. But every server knows from
where somebody is connected to it. If that is not agentree's end of the connection, something passes it on. Unless that
is Docker on this machine or a port in `trusted-ports`, agentree changes nothing on that server.

The name of a copy ends with eight random letters and digits, and a comment in the database says to which checkout it
belongs. So a wrong name in a file is not enough to lose a database. Commands such as `rails db:reset` make a database
anew without that comment. But nobody else knows the end of its name, so it still counts as the checkout's own and is
deleted with it.

A copy gets its name when it is complete, and then belongs to whoever works with it. So it is never replaced. If it has
other migrations than the branch, agentree says so. Which of them should run is not its decision.

## Docker Compose

Compose finds the containers, networks and volumes of a project by its name, which is that of the directory or one that
the file sets. Both can be the same in every checkout, and then `docker compose down -v` in one deletes the data of the
main checkout. So a checkout has one more Compose file, which Compose reads after those of the project. It gives the
project another name, and replaces whatever would still be the same everywhere.

Compose does not read this file if a command names the files itself with `-f`. It still reads `.env`, so the name of the
project is written there as well. But what the project's own file says about volumes and containers could only be
changed in that file, which belongs to the project's history. So agentree warns about volumes with a fixed name.

Files for other machines, with a word such as `prod` or `staging` in their names, are left alone: whoever deploys with
them means the project on the server.

agentree starts no containers. That is up to whoever needs them.

## Giving back and interruptions

Giving a checkout back takes 0.03 s (m), because only the question whether somebody still needs it has to be answered at
once. The rest happens in a background process that ends when it is done. Databases and containers are deleted apart
from the directory, so that another branch can have it before they are gone.

Changes in packages, build results and logs are not kept, because nobody can tell them from what tools write there. Of
all other ignored files, agentree has to find those that somebody has made or changed. Their times are not enough: files
that are moved keep them. So agentree remembers the number that the file system has given to each directory, in
`agentree-dirs.json` in git's directory for the checkout. A directory with another number was moved there by somebody.
If that list is missing, rather too much is kept than too little.

Uncommitted work keeps the databases and volumes of its checkout: whoever goes on with it needs the data as well.

agentree can be killed at any time. The order of its steps makes sure that the next command can tell what happened: a
state is written before the work that it describes, a lock that ends with its process tells an interrupted preparation
from one that still runs, and deleting starts with one rename.

As soon as all files are there, a checkout counts as somebody's. Installing packages and the project's own commands can
take minutes, and somebody may begin to work in the meantime. So from then on, what is new in it is kept, and an
interrupted preparation goes on where it was.

## Who works in a checkout

agentree asks the system which programs run in a checkout. When it is given back, its servers have to end, because the
next branch gets their ports. But somebody may need what else runs there, such as a computation that takes days, and
ending that is much worse than refusing. So agentree only ends servers on ports of the checkout and programs that it
knows, such as language servers, and only if nobody has started them by hand. In a sandbox that hides other programs,
the answer is always "maybe", and then nothing is taken away.

A shell that waits at its prompt does not count, because people leave terminals open for days. A shell that runs a
script does, also if the script has opened another shell: it may go on afterwards.

## Copied, moved and missing directories

A copy of a repository says the same about its checkouts, ports and databases as the original, so it cannot tell that it
is a copy. So agentree remembers outside of the repository when a certain file in it was last changed. Moving the
repository does not change that time. A copy has another one, because no program can choose it.

The checkouts of a copy get databases and ports of their own, but not before somebody asks for one of these checkouts,
and the databases from before stay. This is also true for a backup in the place of the original: nobody can tell whether
the original is still used somewhere else.

If the directory of a checkout is missing, somebody may have moved it and go on there. So its databases stay for 30
days. `git worktree remove` also deletes git's entry for it, and then they are deleted soon. But if the directory with
all checkouts is missing as well, git may only have cleaned up, so they stay in that case, too.

## Git hooks

All checkouts share git's hooks and settings, and tools such as pre-commit and nbstripout write the path of the checkout
into them in which they run. When this checkout is given back, agentree makes them lead to the main checkout, if that
has the same program: a hook without its tool makes every commit fail.

## Claude Code and other agents

Claude Code asks a hook for new worktrees and uses the directory that the hook prints. Other hooks tell a session what
it has: ports, databases, start commands, and what is left to do.

When a subagent ends, Claude Code keeps its worktree and does not call the hook for removing it. So agentree gives the
checkout back itself if the subagent has changed nothing. It waits ten minutes first, because a message can tell the
subagent to go on. It also waits for other subagents that this one has started, and for the commands of one in the
background, because Claude Code wakes it when they end.

Somebody may resume a session days later, and if its checkout is gone, Claude Code goes on in the directory in which it
was started, usually the main checkout. So if there are too many checkouts, those of subagents go before those of
sessions.

Commands in Bash get the variables of the checkout from a line that calls `agentree env`. The variables themselves
cannot be written down for a session, because its subagents use the same file but may work in other checkouts.

There is no such interface that all agents share. For the others, `agentree adopt` prepares a worktree that already
exists.

## Trust

A branch can come from a stranger. So the configuration of agentree is only read from the main checkout, names of files
and branches are never put into a shell command without quotes, and nothing outside of the checkout is written because
of something that a branch contains. Shells and git run the values of some variables, so one that only the branch has in
a tracked file is not passed on.

Package managers and the setup commands of the project do run code of the branch, as they do in every other checkout. If
the sandbox of Claude Code is on, they do not: hooks run outside of that sandbox, and would be a way out of it. The
agent gets the commands instead and runs them inside.

## Systems

| | macOS | Linux | Windows |
|---|---|---|---|
| Copies | a whole tree with one call (`clonefile`) | file by file, several threads | file by file, several threads |
| Tracked files | copied with their times and index | written by git | written by git |
| Programs in a checkout | `libproc` | `/proc` | the current directory in the memory of each process |
| Open files | no obstacle | no obstacle | a directory in use cannot be renamed |

macOS examines each program and library when it is first used, and a copy counts as new. That takes 0.4 to 0.9 s for a
large one and 5 s for a Python environment with several, after which the result is remembered. agentree has the copied
packages examined in the background: the first import then takes 0.8 s (m). It leaves out build directories, because the
first build replaces the programs there, and the service of macOS can crash if a file is deleted while it looks.

## What I left

- Sharing `node_modules` through a link: a checkout can then only have the packages of one lockfile. Installing in one
  changes the others, and Turbopack rejects such a link unless a setting allows it.
- Sharing one Cargo target directory: Cargo gives the crates of all checkouts the same names, so one runs the code of
  another.
- overlayfs: it copies nothing at all, but exists only on Linux. Ubuntu and Docker block it by default, editors and
  Docker do not see the files, and the main checkout must not change underneath.
- A disk image per checkout: on macOS 0.55 s to attach, and the first `git status` took 4 s (m).
- A container or virtual machine per checkout: it separates best. But it needs an image that is kept up to date, and
  memory for each. agentree can be used inside of one.
- A database server per checkout: up to 150 MB of memory each (m), and somebody has to start and stop it.
- A proxy with a name for each checkout: one more program that has to run, and the way to it is open to every other
  program. Browsers resolve `shop-1.localhost` without help.
- Spare checkouts that are made in advance: a new one takes 0.2 s. A spare one is outdated as soon as the main checkout
  changes.
- Copying with several threads on macOS: the system copies one tree at a time, so it is no faster (m).
- Guessing ports in source code: a port that is written into the code cannot be changed from outside. agentree only
  reads the settings of a few tools, such as Vite, Next.js and Playwright, and names those that lead to the main
  checkout.

## Sources

- Claude Code: [hooks](https://code.claude.com/docs/en/hooks.md),
  [worktrees](https://code.claude.com/docs/en/worktrees.md), [sandboxing](https://code.claude.com/docs/en/sandboxing.md)
- Other tools: [Codex](https://learn.chatgpt.com/docs/environments/local-environment),
  [Cursor and Grok Build](https://docs.grok.com/build/agents-window/configuration/worktrees.md),
  [VS Code](https://github.com/microsoft/vscode/blob/1.151.1/extensions/git/src/repository.ts),
  [Zed](https://zed.dev/docs/tasks)
- Cargo and shared target directories: [cargo#12516](https://github.com/rust-lang/cargo/issues/12516)
- Turbopack and linked packages: [next.js#98111](https://github.com/vercel/next.js/issues/98111)
- Gradle's configuration cache: [gradle#36392](https://github.com/gradle/gradle/issues/36392)
- TypeScript and times:
  [buildtask.go in 7.1.2](https://github.com/microsoft/TypeScript/blob/v7.1.2/tsc/internal/execute/build/buildtask.go)
- macOS examines copies again: [uv#18577](https://github.com/astral-sh/uv/issues/18577),
  [uv#21324](https://github.com/astral-sh/uv/pull/21324), [cargo#17467](https://github.com/rust-lang/cargo/issues/17467)
- Postgres: [copying files](https://www.postgresql.org/docs/19/runtime-config-resource.html#GUC-FILE-COPY-METHOD),
  [dbcommands.c](https://github.com/postgres/postgres/blob/REL_19_STABLE/src/backend/commands/dbcommands.c)
- Redis: [databases and messages](https://redis.io/docs/latest/develop/pubsub/)
- SQLite: [locks](https://www.sqlite.org/lockingv3.html), [WAL files](https://www.sqlite.org/walformat.html)
- Compose: [project names](https://docs.docker.com/compose/how-tos/project-name/),
  [merging files](https://docs.docker.com/reference/compose-file/merge/)
- Cookies and ports: [RFC 6265bis, section 8.5](https://www.ietf.org/archive/id/draft-ietf-httpbis-rfc6265bis-22.html)
- overlayfs without root:
  [Ubuntu's restriction](https://discourse.ubuntu.com/t/understanding-apparmor-user-namespace-restriction/58007),
  [Docker's profile](https://github.com/moby/profiles/blob/main/seccomp/default.json)
- git worktrees: [what they share](https://git-scm.com/docs/git-worktree)
