//! Databases and containers. Some of these tests need programs that are not on every machine:
//!
//! ```sh
//! AGENTREE_TEST_POSTGRES=postgres://postgres:pw@127.0.0.1:5432/postgres AGENTREE_TEST_POSTGRES_CONTAINER=postgres \
//!     AGENTREE_TEST_REDIS=127.0.0.1:6379 cargo test --test services -- --ignored
//! ```

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "this is test code")]

mod common;

use common::{Lab, Said, read, say, write};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Command;

fn docker(lab: &Lab, dir: &Path, args: &[&str]) -> Said {
    say(lab.command("docker", dir).args(args))
}

/// A program that stands for Docker. It writes down how it is called. For `compose`, it prints the file `answer.json`
/// of the directory in which it is started, and for other commands what [`Self::has`] was told. On Unix, it fills in
/// variables as Compose does: from its environment, or else from the file that `--env-file` names. It writes down which
/// of them were in its environment if their names begin with `BRANCH`. Three more tell how it was asked: `all` is set if
/// it is about all profiles, `unresolved` if it is not to read environment files of services, and `part` if something may
/// be missing. If there is a file `off` next to it, only `compose` works, as if the server of Docker were not running.
struct StandIn<'a> {
    lab: &'a Lab,
    dir: PathBuf,
}

impl<'a> StandIn<'a> {
    fn beside(lab: &'a Lab) -> Self {
        let dir = lab.root().join("docker");
        common::write_program(
            &dir,
            "docker",
            r#"here=$(dirname "$0")
            echo "$*" >> "$here/calls"
            [ "$1" = compose ] || { [ ! -e "$here/off" ] || exit 1; cat "$here/$1.txt" 2> /dev/null; exit 0; }
            case "$*" in *--profile*) all=1 ;; esac
            case "$*" in *--no-env-resolution*) unresolved=1 ;; esac
            case "$*" in *--no-consistency*) part=1 ;; esac
            env | grep '^BRANCH' >> "$here/calls"
            for word; do [ "$before" != --env-file ] || file=$word; before=$word; done
            while IFS='=' read -r name value; do
                case "$name" in [A-Z]*) eval "$name=\${$name-\"$value\"}" ;; esac
            done < "$file"
            eval "echo \"$(sed 's/"/\\"/g' answer.json)\"""#,
            // Only one program at a time can write to a file like that.
            "rem\r\n:again\r\n@>>\"%~dp0calls\" echo %*|| goto again\r\n\
             @if \"%1\"==\"compose\" (type answer.json) else if exist \"%~dp0off\" (exit /b 1) \
             else if exist \"%~dp0%1.txt\" type \"%~dp0%1.txt\"",
        );
        Self { lab, dir }
    }

    /// Agentree in a directory with this Docker.
    fn agentree(&self, dir: &Path, args: &[&str]) -> Command {
        let mut command = self.lab.command(env!("CARGO_BIN_EXE_agentree"), dir);
        command.env("PATH", common::path_with(&self.dir)).args(args);
        command
    }

    /// Runs it. It must succeed.
    fn agentree_in(&self, dir: &Path, args: &[&str]) -> Said {
        let said = say(&mut self.agentree(dir, args));
        assert_eq!(said.code, 0, "agentree {args:?}: {}", said.err);
        said
    }

    fn checkout(&self, branch: &str) -> PathBuf {
        PathBuf::from(self.agentree_in(&self.lab.main, &["new", branch]).out.trim_end())
    }

    /// What the program prints if `command` is the first word.
    fn has(&self, command: &str, lines: &[String]) {
        std::fs::write(self.dir.join(format!("{command}.txt")), lines.join("\n") + "\n").unwrap();
    }

    /// The calls that contain a word, in order.
    fn calls_with(&self, word: &str) -> Vec<String> {
        let calls = std::fs::read_to_string(self.dir.join("calls")).unwrap_or_default();
        let has_word = |line: &&str| line.split_whitespace().any(|known| known == word);
        calls.lines().filter(has_word).map(|line| line.trim_end().to_owned()).collect()
    }
}

/// Files of a repository that uses Compose.
const WITH_COMPOSE: [(&str, &str); 3] =
    [(".gitignore", ".env\n"), ("compose.yaml", "services: {}\n"), ("answer.json", r#"{"services": {}}"#)];

#[test]
fn only_what_has_the_name_of_the_checkout_is_deleted() {
    let api = [("api/compose.yaml", ""), ("api/answer.json", "{}")];
    let lab =
        Lab::new(&[&[WITH_COMPOSE[0], ("infra/compose.yaml", ""), ("infra/answer.json", "{}")][..], &api].concat());
    let docker = StandIn::beside(&lab);
    let top = docker.checkout("a");
    let [own, other] = ["api", "infra"].map(|dir| value(&top.join(dir), "COMPOSE_PROJECT_NAME"));
    let label = format!("x=y,com.docker.compose.project={own},com.docker.compose.project.config_files=a,b");
    docker.has("ps", &[format!("1 {label}"), "2 com.docker.compose.project=shop".into(), "3 x=y".into()]);
    // Podman prints labels in another way. A project can also use names that others have.
    let (volume, network) = (format!("{own}_data map[{}]", label.replace('=', ":").replace(',', " ")), "proxy");
    // The project can put names together itself.
    let own_volume = format!("db-{own}-data {label}");
    // Two projects of the checkout can use the same volume or image, and then either of them may have made it.
    let shared = [format!("{own}_shared com.docker.compose.project={other}"), format!("{other}_shared {label}")];
    docker.has("volume", &[&[volume, format!("shop-data {label}"), own_volume][..], &shared].concat());
    docker.has("network", &[format!("{own}_default {label}"), format!("{network} {label}")]);
    docker.has("image", &[format!("{own}-web:latest 5"), "shop-web:dev 6".into(), "<none>:<none> 7".into()]);
    docker.agentree_in(&lab.main, &["rm", "a"]);
    lab.settle();
    let expected = [
        "rm --force --volumes 1".to_owned(),
        format!("network rm {own}_default"),
        format!("volume rm {own}_data db-{own}-data {own}_shared {other}_shared"),
        // The stand-in shows the same images to both.
        format!("image rm {own}-web:latest 7"),
        format!("image rm {own}-web:latest 7"),
    ];
    assert_eq!(docker.calls_with("rm"), expected);
}

#[test]
fn containers_that_cannot_be_deleted_are_listed() {
    let lab = Lab::new(&WITH_COMPOSE);
    let docker = StandIn::beside(&lab);
    let own = value(&docker.checkout("a"), "COMPOSE_PROJECT_NAME");
    let windows = "echo Cannot connect>&2& exit /b 1";
    common::write_program(&docker.dir, "docker", "echo Cannot connect >&2; exit 1", windows);
    docker.agentree_in(&lab.main, &["rm", "--purge", "a"]);
    lab.wait_for(&format!("cannot delete the containers of {own}: docker ps failed: Cannot connect"));
}

#[test]
fn containers_that_cannot_be_deleted_yet_do_not_concern_the_next_branch() {
    let lab = Lab::new(&WITH_COMPOSE);
    let docker = StandIn::beside(&lab);
    let own = value(&docker.checkout("a"), "COMPOSE_PROJECT_NAME");
    docker.has("ps", &[format!("1 com.docker.compose.project={own}")]);
    write(&docker.dir, &[("off", "")]);
    docker.agentree_in(&lab.main, &["rm", "a"]);
    let start = std::time::Instant::now();
    while !lab.slots().iter().any(|slot| slot["phase"] == "free" && slot["spent"] == false) {
        assert!(start.elapsed().as_secs() < 20, "{:#?}", lab.slots());
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    docker.checkout("b");
    let slot = lab.slots().into_iter().find(|slot| slot["phase"] == "ready").unwrap();
    assert_eq!([&slot["leftovers"], &slot["problems"]], [&json!([]); 2]);
    std::fs::remove_file(docker.dir.join("off")).unwrap();
    // Nothing begins as long as the background process still runs that has just given up.
    while docker.calls_with("rm").is_empty() && start.elapsed().as_secs() < 20 {
        docker.checkout("b");
    }
    lab.settle();
    assert_eq!(docker.calls_with("rm"), ["rm --force --volumes 1"]);
}

/// On Linux, a container that runs as root makes such files. On macOS, anybody can.
#[cfg(target_os = "macos")]
#[test]
fn a_file_that_cannot_be_deleted_does_not_keep_containers_alive() {
    for how in [&["rm", "a"][..], &["rm", "--purge", "a"]] {
        let lab = Lab::new(&[&WITH_COMPOSE[1..], &[(".gitignore", ".env\ndist\n"), ("package.json", "{}")]].concat());
        let docker = StandIn::beside(&lab);
        let top = docker.checkout("a");
        let own = value(&top, "COMPOSE_PROJECT_NAME");
        docker.has("ps", &[format!("1 com.docker.compose.project={own}")]);
        common::write(&top, &[("dist/a.js", "")]);
        say(lab.command("chmod", &top).args(["+a", "everyone deny delete,delete_child", "dist", "dist/a.js"]));
        docker.agentree_in(&lab.main, how);
        let start = std::time::Instant::now();
        while docker.calls_with("rm").is_empty() && start.elapsed().as_secs() < 10 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        say(lab.command("chmod", lab.root()).args(["-R", "-N", "."]));
        assert_eq!(docker.calls_with("rm"), ["rm --force --volumes 1"], "{how:?}");
    }
}

#[test]
fn containers_go_on_only_if_somebody_works_in_a_checkout_that_is_let_go() {
    let lab = Lab::new(&WITH_COMPOSE);
    let docker = StandIn::beside(&lab);
    let projects = ["a", "b"].map(|branch| value(&docker.checkout(branch), "COMPOSE_PROJECT_NAME"));
    docker.has("ps", &projects.each_ref().map(|name| format!("{name}-db com.docker.compose.project={name}")));
    // The first one has a guest, and the second one only work that is not finished.
    let [first, second] = [1, 2].map(|number| lab.root().join(format!("shop-{number}")));
    let mut guest = lab.command(if cfg!(windows) { "findstr" } else { "cat" }, &first);
    let mut guest = guest.args(cfg!(windows).then_some("x")).stdin(std::process::Stdio::piped()).spawn().unwrap();
    common::write(&second, &[("a.txt", "work")]);
    docker.agentree_in(&lab.main, &["rm", "--force", "a", "b"]);
    let start = std::time::Instant::now();
    while docker.calls_with("stop").is_empty() && start.elapsed().as_secs() < 10 {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    drop(guest.stdin.take());
    guest.wait().unwrap();
    assert_eq!(docker.calls_with("stop"), [format!("stop {}-db", projects[1])]);
}

#[test]
fn a_directory_that_is_used_again_gets_another_name_for_its_containers() {
    let lab = Lab::new(&[&WITH_COMPOSE[..], &[("agentree.toml", "reuse-paths = true\n")]].concat());
    let docker = StandIn::beside(&lab);
    publish(&lab.main, &[5432]);
    lab.commit("a server");
    let first = docker.checkout("a");
    let old = value(&first, "COMPOSE_PROJECT_NAME");
    assert!(first.join(OURS).exists());
    docker.agentree_in(&lab.main, &["rm", "a"]);
    lab.settle();
    // Without an answer of Compose, there is nothing to put in the place of our file, which has the old name.
    common::write(&lab.main, &[("compose.yaml", "services: [")]);
    lab.git(&["rm", "-q", "answer.json"]);
    lab.commit("no answer");
    let second = docker.checkout("b");
    assert_eq!(second, first);
    assert_ne!(value(&second, "COMPOSE_PROJECT_NAME"), old);
    assert!(!second.join(OURS).exists());
}

#[test]
fn two_users_of_one_docker_do_not_get_the_same_name() {
    // Each of these has a register of ports of its own.
    let labs = [Lab::new(&WITH_COMPOSE), Lab::new(&WITH_COMPOSE)];
    let [a, b] = labs.each_ref().map(|lab| StandIn::beside(lab).checkout("a"));
    assert_eq!(a.file_name(), b.file_name());
    assert_ne!(value(&a, "COMPOSE_PROJECT_NAME"), value(&b, "COMPOSE_PROJECT_NAME"));
}

/// Writes a Compose file and the answer that belongs to it: a server that publishes these ports.
fn publish(top: &Path, ports: &[u16]) {
    let ports: Vec<_> = ports.iter().map(|port| json!({"target": port, "published": port.to_string()})).collect();
    let project = json!({"services": {"db": {"image": "x", "ports": ports}}}).to_string();
    common::write(top, &[("compose.yaml", &project), ("answer.json", &project)]);
}

/// The ports that our file gives to a checkout, by the port in the container.
fn ports(top: &Path) -> BTreeMap<String, String> {
    let text = read(top.join(OURS));
    let entries = text.lines().filter_map(|line| line.trim().trim_matches(['"', ',']).strip_suffix("/tcp"));
    entries.filter_map(|entry| entry.split_once(':')).map(|(own, port)| (port.to_owned(), own.to_owned())).collect()
}

const OURS: &str = "compose.override.yml";

/// Writes a Compose file and the answer that belongs to it: a server of the project that publishes a port. The ports can
/// be variables.
#[cfg(unix)]
fn serve(top: &Path, published: &str, port: &str) {
    let service = format!(r#"{{"build": {{}}, "ports": [{{"target": {port}, "published": "{published}"}}]}}"#);
    let project = format!(r#"{{"services": {{"web": {service}}}}}"#);
    common::write(top, &[("compose.yaml", &project), ("answer.json", &project)]);
}

#[cfg(unix)]
#[test]
fn a_server_in_a_container_is_reached_if_a_variable_sets_its_port() {
    let same = "WEB_PORT=4000\nAPP_PORT=4000\n";
    let demanded = "${WEB_PORT:?required variable WEB_PORT is missing a value}";
    for (settings, port, expected) in [
        (same, "${WEB_PORT}", "${WEB_PORT:-4000}"),
        (same, "${APP_PORT}", "${APP_PORT:-4000}"),
        // We set this one ourselves for programs that run in a checkout.
        ("", "${PORT:-4000}", "${PORT:-4000}"),
        ("", demanded, "${WEB_PORT}"),
    ] {
        let lab = Lab::new(&WITH_COMPOSE);
        serve(&lab.main, port, port);
        lab.commit("a server");
        write(&lab.main, &[(".env", settings)]);
        let docker = StandIn::beside(&lab);
        let top = docker.checkout("a");
        let first = ports(&top);
        assert_eq!(first.keys().collect::<Vec<_>>(), [expected], "{}", read(top.join(OURS)));
        assert_eq!((docker.agentree_in(&top, &["adopt"]).code, ports(&top)), (0, first));
    }
}

#[cfg(unix)]
#[test]
fn what_compose_says_about_one_checkout_is_right_for_all() {
    let lab = Lab::new(&WITH_COMPOSE);
    let docker = StandIn::beside(&lab);
    write(&lab.main, &[(".env", "APP_PORT=4000\nWEB_PORT=4000\nADDRESS=127.0.0.1:4000\nLINK=:${APP_PORT}\n")]);
    let first = docker.checkout("a");
    let published = [("${APP_PORT}", "b"), ("${WEB_PORT}", "c"), ("${ADDRESS#127.0.0.1:}", "d"), ("${LINK#:}", "e")];
    for (published, other) in published {
        // This one has other settings than the main checkout when Compose is asked.
        serve(&first, published, "6379");
        docker.checkout("a");
        lab.commit_in(&first, "a server");
        lab.git(&["merge", "-q", "a"]);
        let asked = docker.calls_with("config").len();
        let second = docker.checkout(other);
        assert_eq!(docker.calls_with("config").len(), asked);
        for top in [&first, &second] {
            assert_eq!(ports(top)["6379"], value(top, "APP_PORT"), "{published}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_session_in_one_checkout_does_not_change_what_compose_says_about_another() {
    let lab = Lab::new(&WITH_COMPOSE);
    let docker = StandIn::beside(&lab);
    serve(&lab.main, "${PORT:-4000}", "6379");
    lab.commit("a server");
    let mut command = docker.agentree(&lab.main, &["new", "a"]);
    assert_eq!(say(command.envs([("PORT", "20990"), ("AGENTREE_PORT", "20990")])).code, 0);
    assert_eq!(lab.slots()[0]["ports"].as_object().unwrap().keys().collect::<Vec<_>>(), ["4000"]);
}

#[cfg(unix)]
#[test]
fn services_that_nobody_starts_here_do_not_keep_others_from_being_separated() {
    let missing = "${unresolved:?env file .env.production not found}";
    // The number that stands for a variable is not the name of a volume.
    let volume = "${all:+${CERTS:?required variable CERTS is missing}${unknown:?refers to undefined volume}}";
    for (image, note) in [(missing, None), (volume, Some("CERTS: required variable CERTS is missing"))] {
        let service = format!(r#"{{"image": "{image}", "profiles": ["prod"]}}"#);
        let project = format!(r#"{{"services": {{"db": {{"container_name": "db"}}, "prod": {service}}}}}"#);
        let compose = ("compose.yaml", "services: {prod: {profiles: [prod]}}");
        let lab = Lab::new(&[WITH_COMPOSE[0], compose, ("answer.json", &project)]);
        let said = StandIn::beside(&lab).agentree_in(&lab.main, &["new", "a"]);
        assert!(read(Path::new(said.out.trim_end()).join(OURS)).contains("\"container_name\": !reset null"));
        assert_eq!(said.err.contains("Compose: "), note.is_some(), "{}", said.err);
        assert!(note.is_none_or(|note| said.err.contains(note)), "{}", said.err);
    }
}

/// Compose names one missing variable after the other if they are in several files.
#[cfg(unix)]
#[test]
fn compose_gets_all_variables_that_it_demands() {
    let demand = |name: &str| format!("${{{name}:?required variable {name} is missing a value}}");
    let image = ["A", "B", "C"].map(demand).concat();
    let answer = format!(r#"{{"services": {{"db": {{"container_name": "db", "image": "{image}"}}}}}}"#);
    let lab = Lab::new(&[WITH_COMPOSE[0], WITH_COMPOSE[1], ("answer.json", &answer)]);
    let said = StandIn::beside(&lab).agentree_in(&lab.main, &["new", "a"]);
    assert!(!said.err.contains("Compose: "), "{}", said.err);
    assert!(read(Path::new(said.out.trim_end()).join(OURS)).contains("\"container_name\": !reset null"));
}

/// As with `docker compose -f compose.yaml -f docker/compose.dev.yaml`.
#[cfg(unix)]
#[test]
fn a_file_that_is_only_a_part_of_a_project_is_treated_like_all_that_people_have_to_name() {
    for (more, is_tied) in [("", false), (r#", "container_name": "web""#, true)] {
        let image = "${part:?service web has neither an image nor a build context specified}";
        let answer = format!(r#"{{"services": {{"web": {{"image": "{image}"{more}}}}}}}"#);
        let part = [("docker/compose.dev.yaml", "services: {}\n"), ("docker/answer.json", &*answer)];
        let lab = Lab::new(&[&WITH_COMPOSE[..], &part].concat());
        let said = StandIn::beside(&lab).agentree_in(&lab.main, &["new", "a"]);
        let note =
            "Compose: docker compose -f docker/compose.dev.yaml can mean ports, names or data of the main checkout";
        let notes: Vec<_> = said.err.lines().filter_map(|line| Some(&line[line.find("Compose: ")?..])).collect();
        assert_eq!(notes, if is_tied { vec![note] } else { vec![] });
        assert!(!Path::new(said.out.trim_end()).join("docker/.env").exists());
    }
}

#[cfg(unix)]
#[test]
fn whoever_puts_a_server_into_a_container_learns_how_the_settings_lead_to_it() {
    let lab = Lab::new(&[(".gitignore", ".env*\n"), WITH_COMPOSE[1], WITH_COMPOSE[2]]);
    let docker = StandIn::beside(&lab);
    let address = "API_URL=http://localhost:4000\n";
    write(&lab.main, &[(".env", address), (".env.local", ""), (".env.test", address)]);
    let top = docker.checkout("a");
    serve(&top, "4000", "4000");
    let said = docker.agentree_in(&lab.main, &["run", "a", "--", "git", "--version"]).err;
    assert!(said.contains("in a container of its own is still in .env and .env.test; run: agentree adopt"), "{said}");
    let said = docker.agentree_in(&top, &["adopt"]).err;
    assert!(!said.contains("Compose: "), "{said}");
    assert_eq!(value(&top, "API_URL"), format!("http://localhost:{}", ports(&top)["4000"]));
    // There is nothing more to say or to do.
    write(&top, &[("compose.dev.yaml", "")]);
    let said = docker.agentree_in(&lab.main, &["run", "a", "--", "git", "--version"]).err;
    assert!(!said.contains("Compose: "), "{said}");
}

#[cfg(unix)]
#[test]
fn settings_that_lead_to_those_of_another_project_give_it_that_name() {
    let lab = Lab::new(&[&WITH_COMPOSE[1..], &[(".gitignore", "/.env\n"), ("docker/compose.yaml", "")]].concat());
    write(&lab.main, &[(".env", "A=1\n"), ("docker/answer.json", "{}")]);
    std::os::unix::fs::symlink("../.env", lab.main.join("docker/.env")).unwrap();
    lab.commit("another project");
    let docker = StandIn::beside(&lab);
    let said = docker.agentree_in(&lab.main, &["new", "a"]);
    let top = PathBuf::from(said.out.trim_end());
    let name = value(&top, "COMPOSE_PROJECT_NAME");
    let note = format!(
        "Compose: docker/.env does not lead to what this checkout has of its own; use instead: docker compose \
         --project-name {name}-docker -f "
    );
    assert!(said.err.contains(&note), "{}", said.err);
    // Nothing has changed since then, although we have written what the link leads to.
    let said = docker.agentree_in(&lab.main, &["run", "a", "--", "git", "--version"]).err;
    assert!(!said.contains("Compose: "), "{said}");
}

/// What Compose says about a project that uses a network of others with this name.
#[cfg(unix)]
fn with_network(name: &str) -> String {
    let network = format!(r#"{{"name": "{name}", "external": true}}"#);
    format!(r#"{{"services": {{"web": {{"networks": {{"x": null}}}}}}, "networks": {{"x": {network}}}}}"#)
}

/// A Compose file can include others from the net, with values of variables in their addresses.
#[cfg(unix)]
#[test]
fn compose_must_not_load_anything_from_the_net() {
    let [git, oci] = ["GIT", "OCI"].map(|kind| format!("COMPOSE_EXPERIMENTAL_{kind}_REMOTE"));
    let answer = with_network(&format!("git-${{{git}}}-oci-${{{oci}}}"));
    let allow = format!("export {git}=true\nexport {oci}=true\n");
    let lab = Lab::new(&[WITH_COMPOSE[0], WITH_COMPOSE[1], ("answer.json", &answer), (".envrc", &allow)]);
    let said = StandIn::beside(&lab).agentree_in(&lab.main, &["new", "a"]).err;
    assert!(said.contains("the network git-false-oci-false is"), "{said}");
}

/// Some variables of a process say which programs Docker starts.
#[cfg(unix)]
#[test]
fn variables_of_a_branch_are_not_in_the_environment_of_docker() {
    let answer = with_network("${BRANCH_A}-${BRANCH_B:?required variable BRANCH_B is missing a value}");
    let files = [WITH_COMPOSE[0], WITH_COMPOSE[1], ("answer.json", &answer), (".envrc", "export BRANCH_A=a\n")];
    let lab = Lab::new(&files);
    let docker = StandIn::beside(&lab);
    // It can be there because we were started in another checkout of the same branch.
    let said = say(docker.agentree(&lab.main, &["new", "a"]).env("BRANCH_A", "b")).err;
    assert!(said.contains("the network a-1 is"), "{said}");
    let calls = read(docker.dir.join("calls"));
    assert!(!calls.contains("BRANCH"), "{calls}");
    // The files through which Compose gets them can have secrets.
    let left = common::names_in(&lab.main.join(".git/worktrees/shop-1/agentree"));
    assert!(!left.iter().any(|name| name.ends_with(".env")), "{left:?}");
}

#[test]
fn the_ports_of_containers_follow_the_compose_file() {
    let lab = Lab::new(&WITH_COMPOSE);
    let docker = StandIn::beside(&lab);
    publish(&lab.main, &[5432]);
    lab.commit("a server");
    let top = docker.checkout("a");
    let first = ports(&top);
    publish(&top, &[5432, 1025]);
    docker.checkout("a");
    let second = ports(&top);
    // What runs already is still reached by the same port.
    assert!(second.len() == 2 && second["5432"] == first["5432"], "{first:?} {second:?}");

    publish(&top, &[1025]);
    let input = json!({ "session_id": "s", "hook_event_name": "SessionStart", "cwd": top });
    let said = lab.hook_with(&input, &[("PATH", Path::new(&common::path_with(&docker.dir)))]);
    assert_eq!(
        (said.code, ports(&top)),
        (0, BTreeMap::from([("1025".into(), second["1025"].clone())])),
        "{}",
        said.err
    );
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), " M answer.json\n M compose.yaml");
}

#[test]
fn ports_and_the_rule_for_git_are_written_down_before_there_is_a_file() {
    let lab = Lab::new(&WITH_COMPOSE);
    let docker = StandIn::beside(&lab);
    let top = docker.checkout("a");
    publish(&top, &[5432]);
    // Something is in the way, so that agentree does not come to the end.
    write(&top, &[(&format!("{OURS}/a.txt"), "")]);
    say(&mut docker.agentree(&lab.main, &["new", "a"]));
    assert!(lab.slots()[0]["ports"].as_object().unwrap().contains_key("5432"), "{:?}", lab.slots());
    let rules = read(lab.main.join(".git/info/exclude"));
    assert!(rules.lines().any(|line| line == format!("/{OURS}")), "{rules}");
}

#[test]
fn compose_is_asked_once_about_the_same_files() {
    let lab = Lab::new(&[&WITH_COMPOSE[..], &[("compose.dev.yaml", "services: {}\n")]].concat());
    let docker = StandIn::beside(&lab);
    let top = docker.checkout("a");
    docker.checkout("b");
    assert_eq!(docker.calls_with("config").len(), 2);
    // The second file may be only a part of a project.
    let [call] = &docker.calls_with("--no-consistency")[..] else { panic!("{:?}", docker.calls_with("config")) };
    assert!(call.contains("compose.dev.yaml"), "{call}");
    std::fs::remove_file(top.join("compose.dev.yaml")).unwrap();
    docker.checkout("a");
    assert_eq!(docker.calls_with("config").len(), 2);
    publish(&lab.main, &[5432]);
    lab.commit("a server");
    docker.checkout("c");
    assert_eq!(docker.calls_with("config").len(), 3);
    // This branch has the files from before.
    lab.git(&["branch", "d", "HEAD~1"]);
    docker.checkout("d");
    assert_eq!(docker.calls_with("config").len(), 3);
    // Many other answers do not push out a new one.
    let other = |number: u32| (number.to_string(), json!({"answer": {"Ok": {}}, "time": 0}));
    let others: serde_json::Map<_, _> = (0..1000).map(other).collect();
    std::fs::write(lab.main.join(".git/agentree/compose.json"), json!(others).to_string()).unwrap();
    docker.checkout("e");
    docker.checkout("f");
    assert_eq!(docker.calls_with("config").len(), 5);
}

#[test]
fn a_compose_file_that_compose_cannot_read_is_reported() {
    let lab = Lab::new(&WITH_COMPOSE[..2]);
    let docker = StandIn::beside(&lab);
    for branch in ["a", "b"] {
        let said = docker.agentree_in(&lab.main, &["new", branch]).err;
        assert!(
            said.contains("docker compose --profile \"*\" config failed in the top directory, so containers there"),
            "{said}"
        );
    }
    assert_eq!(docker.calls_with("config").len(), 1);
}

#[test]
fn the_reason_of_a_failure_is_the_first_line_that_is_no_warning() {
    let lab = Lab::new(&WITH_COMPOSE);
    let docker = StandIn::beside(&lab);
    // This is what Docker says without its plugin for Compose.
    let lines = ["level=warning msg=x", "unknown flag: --project-name", "Usage: docker COMMAND", "Run docker --help"];
    let unix = lines.map(|line| format!("echo '{line}' >&2; ")).concat() + "exit 125";
    let windows = lines.map(|line| format!("echo {line}>&2& ")).concat() + "exit /b 125";
    common::write_program(&docker.dir, "docker", &unix, &windows);
    let said = docker.agentree_in(&lab.main, &["new", "a"]).err;
    assert!(said.contains("The reason: unknown flag: --project-name\n"), "{said}");
}

#[test]
fn a_checkout_keeps_its_ports_while_compose_cannot_read_the_files() {
    let lab = Lab::new(&WITH_COMPOSE);
    let docker = StandIn::beside(&lab);
    publish(&lab.main, &[5432]);
    lab.commit("a server");
    let top = docker.checkout("a");
    let before = ports(&top);
    common::write(&top, &[("compose.yaml", "services: [")]);
    std::fs::rename(top.join("answer.json"), top.join("later.json")).unwrap();
    let said = docker.agentree_in(&lab.main, &["new", "a"]).err;
    assert!(
        said.contains("docker compose --profile \"*\" config failed") && said.contains("run: agentree adopt"),
        "{said}"
    );
    assert_eq!(ports(&top), before);
    // Only something outside of the Compose files has changed, and somebody does what the note says.
    std::fs::rename(top.join("later.json"), top.join("answer.json")).unwrap();
    let said = docker.agentree_in(&top, &["adopt"]).err;
    assert!(!said.contains("Compose:"), "{said}");
}

#[test]
fn containers_get_ports_as_soon_as_docker_is_in_the_path() {
    for dir in ["", "infra"] {
        let lab = Lab::new(&WITH_COMPOSE[..1]);
        let docker = StandIn::beside(&lab);
        publish(&lab.main.join(dir), &[5432]);
        lab.commit("a server");
        // Whoever starts a hook may have another path than a terminal. This directory shows that there is a Docker.
        std::fs::create_dir(lab.root().join(".docker")).unwrap();
        let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
        command.envs(["HOME", "USERPROFILE"].map(|name| (name, lab.root())));
        let said = say(command.args(["new", "a"]).env("PATH", path_without_docker(&lab)));
        assert_eq!(said.code, 0, "{}", said.err);
        assert!(said.err.contains("The reason: docker is not in PATH"), "{}", said.err);
        let later = docker.agentree_in(&lab.main, &["new", "a"]).err;
        assert!(!later.contains("Compose: "), "{later}");
        assert_eq!(ports(&Path::new(said.out.trim_end()).join(dir)).len(), 1);
    }
}

/// The variable `PATH` without Docker and Podman. On many systems they are in the same directory as git.
fn path_without_docker(lab: &Lab) -> std::ffi::OsString {
    let has = |dir: &Path, name: &str| dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)).exists();
    let path = std::env::var_os("PATH").unwrap();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    let git = dirs.iter().find(|dir| has(dir, "git")).unwrap().join("git");
    let own = lab.root().join("git");
    if cfg!(unix) {
        common::write_program(&own, "git", &format!("exec '{}' \"$@\"", git.display()), "");
    }
    let others = dirs.into_iter().filter(|dir| !has(dir, "docker") && !has(dir, "podman"));
    std::env::join_paths([own].into_iter().chain(others)).unwrap()
}

#[test]
fn settings_that_somebody_has_deleted_are_not_replaced_by_some_for_compose_alone() {
    let lab = Lab::new(&WITH_COMPOSE);
    let docker = StandIn::beside(&lab);
    publish(&lab.main, &[5432]);
    lab.commit("a server");
    common::write(&lab.main, &[(".env", "TOKEN=1\n")]);
    let top = docker.checkout("a");
    let ours = read(top.join(OURS));
    lab.git_in(&top, &["clean", "-q", "-d", "-x", "--force"]);
    docker.checkout("a");
    // A program without its settings says so. Our file has the name of the project, too.
    assert_eq!((read(top.join(OURS)), top.join(".env").exists()), (ours, false));
    // Somebody brings back those of the main checkout.
    write(&top, &[(".env", "COMPOSE_PROJECT_NAME=shop\n")]);
    docker.agentree_in(&lab.main, &["run", "a", "--", "git", "--version"]);
    assert_eq!(value(&top, "COMPOSE_PROJECT_NAME"), lab.slots()[0]["compose"][0]);
}

#[test]
fn a_compose_file_that_is_made_in_a_checkout_is_noticed() {
    let lab = Lab::new(&WITH_COMPOSE[..1]);
    let docker = StandIn::beside(&lab);
    let top = docker.checkout("a");
    assert!(!top.join(".env").exists());
    publish(&top, &[5432]);
    docker.checkout("a");
    assert!(ports(&top).contains_key("5432"));
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "?? answer.json\n?? compose.yaml");
}

#[test]
fn settings_that_somebody_has_replaced_lead_to_our_compose_file_again() {
    let lab = Lab::new(&[&WITH_COMPOSE[..], &[("compose.override.yaml", "services: {}\n")]].concat());
    let docker = StandIn::beside(&lab);
    publish(&lab.main, &[5432]);
    // People name the second file with `--env-file`.
    let of_main = (".env.docker", "COMPOSE_PROJECT_NAME=shop\n");
    write(&lab.main, &[(".gitignore", ".env*\n")]);
    lab.commit("a server");
    write(&lab.main, &[of_main]);
    let top = docker.checkout("a");
    let (ours, other) = (read(top.join(".env")), read(top.join(of_main.0)));
    assert!(ours.contains("COMPOSE_PROJECT_NAME=") && ours.contains("COMPOSE_FILE="), "{ours}");
    assert!(other.starts_with("COMPOSE_PROJECT_NAME=shop-1-"), "{other}");
    for command in [&["new", "a"][..], &["run", "a", "--", "git", "--version"]] {
        write(&top, &[(".env", "TOKEN=1\n"), of_main]);
        docker.agentree_in(&lab.main, command);
        assert_eq!(read(top.join(".env")), format!("TOKEN=1\n{ours}"), "{command:?}");
        assert_eq!(read(top.join(of_main.0)), other, "{command:?}");
    }
    std::fs::remove_file(top.join(".env")).unwrap();
    docker.checkout("a");
    assert_eq!(read(top.join(".env")), ours);
    // Every checkout has the same example for settings.
    write(&top, &[(".env", "COMPOSE_PROJECT_NAME=example\n")]);
    docker.checkout("a");
    assert_eq!(read(top.join(".env")), ours);
}

#[test]
fn a_compose_file_that_a_merge_brings_is_noticed_in_every_directory() {
    let lab = Lab::new(&WITH_COMPOSE);
    let docker = StandIn::beside(&lab);
    let top = docker.checkout("a");
    publish(&lab.main.join("infra"), &[5432]);
    lab.commit("another project");
    lab.git_in(&top, &["merge", "-q", "main"]);
    docker.checkout("a");
    assert!(ports(&top.join("infra")).contains_key("5432"));
    // There is nothing new after that.
    let asked = docker.calls_with("config").len();
    write(&lab.main.join(".git/agentree"), &[("compose.json", "{}")]);
    docker.checkout("a");
    assert_eq!(docker.calls_with("config").len(), asked);
}

#[test]
fn whoever_comes_to_a_checkout_learns_how_he_could_delete_data_of_the_main_one() {
    let volume = r#"{"volumes": {"data": {"name": "shop-data"}}}"#;
    let lab = Lab::new(&[WITH_COMPOSE[0], ("docker-compose.dev.yml", volume), ("answer.json", volume)]);
    let docker = StandIn::beside(&lab);
    let top = docker.checkout("a");
    let warning =
        "with -f or elsewhere, docker compose down -v deletes the main checkout's data in the volume shop-data";
    for (dir, args) in [(&lab.main, &["new", "a"][..]), (&lab.main, &["new", "b"]), (&top, &["adopt"])] {
        assert_eq!(docker.agentree_in(dir, args).err.matches(warning).count(), 1, "{args:?}");
    }
    let said = lab.hook("SessionStart", &top, &[]);
    assert_eq!(said.matches(warning).count(), 1, "{said}");
    // This is no place for what somebody has heard already.
    assert!(!docker.agentree_in(&lab.main, &["run", "a", "--", "git", "--version"]).err.contains(warning));
}

#[test]
fn whoever_makes_the_first_checkout_learns_which_files_git_no_longer_shows() {
    let lab = Lab::new(&WITH_COMPOSE[1..]);
    let docker = StandIn::beside(&lab);
    publish(&lab.main, &[5432]);
    lab.commit("a server");
    let note = |branch| docker.agentree_in(&lab.main, &["new", branch]).err;
    let first = note("a");
    assert!(first.contains(&format!("hides from git in all checkouts: {OURS}")), "{first}");
    assert!(!note("b").contains("hides from git"));
    // Somebody may make this one later, and want to commit it.
    write(&lab.main, &[(".env", "A=1\n")]);
    assert_eq!(lab.git(&["status", "--porcelain"]), "?? .env");
}

#[test]
fn git_never_shows_our_compose_file() {
    let of = |rules, ports: &[u16]| {
        let lab = Lab::new(&[&WITH_COMPOSE[1..], &[(".gitignore", rules)]].concat());
        publish(&lab.main, ports);
        lab.commit("a server");
        lab
    };
    let lab = of(".env\n", &[5432]);
    let docker = StandIn::beside(&lab);
    let top = docker.checkout("a");
    let status = |lab: &Lab, top: &Path| lab.git_in(top, &["status", "--porcelain", "--", OURS, "*agentree*", ".env"]);
    // Agentree may have been killed after it had written the file, or somebody has tidied this list.
    std::fs::write(lab.main.join(".git/info/exclude"), "").unwrap();
    assert_eq!(status(&lab, &top), format!("?? {OURS}"));
    publish(&top, &[5432, 1025]);
    docker.checkout("a");
    assert_eq!((status(&lab, &top), ports(&top).len()), (String::new(), 2));

    // Rules of the project are stronger than ours.
    let lab = of("/*\n!/.gitignore\n!/*.yml\n!/*.yaml\n!/*.json\n", &[5432]);
    let top = StandIn::beside(&lab).checkout("a");
    assert_eq!((status(&lab, &top), top.join(OURS).exists()), (String::new(), false));
    let files = value(&top, "COMPOSE_FILE");
    assert!(files.starts_with("compose.yaml") && files.contains("agentree-compose"), "{files}");
}

/// The rules of the project do not count in there, and ours do not count in other checkouts.
#[test]
fn git_does_not_show_our_compose_file_in_a_submodule() {
    let (_library, lab) = Lab::with_submodule(&WITH_COMPOSE[1..]);
    let lib = lab.main.join("lib");
    publish(&lib, &[5432]);
    lab.commit_in(&lib, "a server");
    write(&lab.main, &[(".gitignore", &format!(".env\n{OURS}\n"))]);
    lab.commit("use it");
    let said = StandIn::beside(&lab).agentree_in(&lab.main, &["new", "a"]);
    assert!(said.code == 0 && !said.err.contains("hides from git"), "{}", said.err);
    let lib = Path::new(said.out.trim_end()).join("lib");
    assert!(ports(&lib).contains_key("5432"));
    assert_eq!(lab.git_in(&lib, &["status", "--porcelain"]), "");
}

#[test]
fn direnv_leads_to_our_compose_file_even_if_it_is_made_later() {
    let settings = "export COMPOSE_FILE=compose.yaml\n";
    let lab = Lab::new(&[&WITH_COMPOSE[1..], &[(".gitignore", ".env\n.envrc\n")]].concat());
    write(&lab.main, &[(".envrc", settings)]);
    let docker = StandIn::beside(&lab);
    let top = docker.checkout("a");
    assert_eq!(read(top.join(".envrc")), settings);
    publish(&top, &[5432]);
    docker.checkout("a");
    let ours = read(top.join(".envrc"));
    assert!(ours.starts_with(settings) && ours.contains("agentree-compose.yaml"), "{ours}");
}

#[test]
fn our_compose_file_makes_room_for_one_of_the_project() {
    let lab = Lab::new(&WITH_COMPOSE);
    let docker = StandIn::beside(&lab);
    publish(&lab.main, &[5432]);
    lab.commit("a server");
    let top = docker.checkout("a");
    let before = read(top.join(".env"));
    let of_project = top.join("compose.override.yaml");
    std::fs::write(&of_project, "services: {}\n").unwrap();
    docker.checkout("a");
    assert!(!top.join(OURS).exists());
    let files = value(&top, "COMPOSE_FILE");
    assert!(files.starts_with("compose.yaml") && files.contains("agentree-compose"), "{files}");
    std::fs::remove_file(of_project).unwrap();
    docker.checkout("a");
    assert_eq!(read(top.join(".env")), before);
    assert!(ports(&top).contains_key("5432"));
}

#[test]
fn a_checkout_that_was_moved_still_has_its_containers() {
    let lab = Lab::new(&[&WITH_COMPOSE[..], &[("compose.override.yaml", "services: {}\n")]].concat());
    let docker = StandIn::beside(&lab);
    publish(&lab.main, &[5432]);
    lab.commit("a server");
    let (top, moved) = (docker.checkout("a"), lab.root().join("moved"));
    common::rename(&top, &moved);
    let before = read(moved.join(".env"));
    assert!(before.contains("COMPOSE_FILE=") && before.contains("COMPOSE_PROJECT_NAME="), "{before}");
    docker.agentree_in(&moved, &["adopt"]);
    assert_eq!(read(moved.join(".env")), before);
}

#[test]
fn containers_are_found_after_everything_was_moved() {
    let mut lab = Lab::new(&[&WITH_COMPOSE[..], &[("compose.override.yaml", "services: {}\n")]].concat());
    publish(&lab.main, &[5432]);
    lab.commit("a server");
    let project = value(&StandIn::beside(&lab).checkout("a"), "COMPOSE_PROJECT_NAME");
    lab.settle();
    let moved = lab.root().join("moved");
    std::fs::create_dir(&moved).unwrap();
    for name in ["shop", "shop-1"] {
        common::rename(&lab.root().join(name), &moved.join(name));
    }
    lab.main = moved.join("shop");
    let top = StandIn::beside(&lab).checkout("a");
    assert_eq!((&top, value(&top, "COMPOSE_PROJECT_NAME")), (&moved.join("shop-1"), project));
    let files = value(&top, "COMPOSE_FILE");
    assert!(files.split(if cfg!(windows) { ';' } else { ':' }).all(|file| top.join(file).exists()), "{files}");
}

#[test]
fn a_compose_file_of_ours_is_work_only_if_somebody_has_edited_it() {
    let lab = Lab::new(&WITH_COMPOSE);
    let docker = StandIn::beside(&lab);
    publish(&lab.main, &[5432]);
    lab.commit("a server");
    let changed = docker.checkout("a");
    publish(&changed, &[5432, 1025]);
    docker.checkout("a");
    lab.commit_in(&changed, "another server");
    let edited = docker.checkout("b").join(OURS);
    let text = read(&edited) + "# mine\n";
    std::fs::write(&edited, &text).unwrap();
    docker.checkout("b");
    assert_eq!(read(&edited), text);
    docker.agentree_in(&lab.main, &["rm", "a", "b"]);
    // The background process looks for work, too.
    lab.settle();
    let kept = lab.main.join(".git/agentree/kept");
    assert_eq!(common::names_in(&kept), ["shop-2", "shop-2.json"]);
    assert_eq!(read(kept.join("shop-2").join(OURS)), text);
}

#[test]
fn settings_are_work_only_if_somebody_else_has_changed_them() {
    let lab = Lab::new(&WITH_COMPOSE);
    let docker = StandIn::beside(&lab);
    write(&lab.main, &[(".env", "TOKEN=1\n")]);
    publish(&lab.main, &[5432]);
    lab.commit("a server");
    for (branch, more) in [("a", ""), ("b", "MINE=1\n")] {
        let top = docker.checkout(branch);
        // The settings have to lead to our file, because the project has one that takes its place.
        write(&top, &[("compose.override.yaml", "services: {}\n")]);
        docker.checkout(branch);
        lab.commit_in(&top, "an override file");
        let settings = read(top.join(".env"));
        assert!(settings.contains("COMPOSE_FILE="), "{settings}");
        write(&top, &[(".env", &(settings + more))]);
        let said = docker.agentree_in(&lab.main, &["rm", branch]).err;
        assert_eq!(said.contains(".env"), !more.is_empty(), "{said}");
    }
}

#[test]
fn a_worktree_of_somebody_else_keeps_the_name_of_its_project_or_gets_it_back() {
    let lab = Lab::new(&WITH_COMPOSE);
    let docker = StandIn::beside(&lab);
    publish(&lab.main, &[5432]);
    lab.commit("a server");
    write(&lab.main, &[(".env", "COMPOSE_PROJECT_NAME=shop\nDB_PORT=5432\n")]);
    // He has given it a name and a port of its own, and there may be data already.
    let (mine, settings) = (lab.root().join("mine"), "COMPOSE_PROJECT_NAME=mine\nDB_PORT=5432\n");
    lab.git(&["worktree", "add", "-q", mine.to_str().unwrap()]);
    write(&mine, &[(".env", settings)]);
    let said = docker.agentree_in(&mine, &["adopt"]).err;
    assert!(said.contains("Compose: in the top directory, docker compose can mean ports, names or data of "), "{said}");
    assert_eq!((read(mine.join(".env")).as_str(), mine.join(OURS).exists()), (settings, false));
    assert_eq!(lab.slots()[0]["compose"], json!([]));
    // What Compose says about a part of a project does not hold for a whole one.
    let other = docker.checkout("c");
    assert_eq!(docker.calls_with("config").len(), 2);

    // An editor can have copied the settings from the checkout that was open.
    let (name_of_other, of_other) = (value(&other, "COMPOSE_PROJECT_NAME"), read(other.join(".env")));
    for (branch, settings) in [("a", "A=1\nCOMPOSE_PROJECT_NAME=shop\nB=1\n"), ("b", "A=1\n"), ("d", &of_other)] {
        let top = lab.root().join(branch);
        lab.git(&["worktree", "add", "-q", top.to_str().unwrap()]);
        write(&top, &[(".env", settings)]);
        for _ in 0..2 {
            docker.agentree_in(&top, &["adopt"]);
            assert!(!["shop", &name_of_other].contains(&&*value(&top, "COMPOSE_PROJECT_NAME")), "{branch}");
            assert!(top.join(OURS).exists(), "{branch}");
        }
        docker.agentree_in(&lab.main, &["rm", branch]);
        assert_eq!(read(top.join(".env")), settings);
    }

    // Variables would hold for every project, and so for his as well.
    publish(&mine.join("infra"), &[6379]);
    docker.agentree_in(&mine, &["adopt"]);
    let slots = lab.slots();
    let slot = slots.iter().find(|slot| slot["path"].as_str().unwrap().ends_with("mine")).unwrap();
    assert!(slot["compose"].to_string().ends_with("-infra\"]"), "{slot}");
    assert_eq!(slot["compose_variables"], json!({}));
    assert_eq!(value(&mine, "COMPOSE_PROJECT_NAME"), "mine");
}

// Other systems do not allow such names.
#[cfg(target_os = "linux")]
#[test]
fn a_project_can_be_in_a_directory_whose_name_is_no_text() {
    let lab = Lab::new(&WITH_COMPOSE);
    let docker = StandIn::beside(&lab);
    let name: &std::ffi::OsStr = std::os::unix::ffi::OsStrExt::from_bytes(b"caf\xe9");
    let files = [("compose.yaml", "services: {}\n"), ("answer.json", "{}"), ("api.env", "API_PORT=4000\n")];
    write(&lab.main.join(name), &files);
    lab.commit("another project");
    write(&lab.main.join(name), &[(".env", "COMPOSE_PROJECT_NAME=mine\n")]);
    let own = value(&docker.checkout("a").join(name), "COMPOSE_PROJECT_NAME");
    assert!(own.ends_with("-caf"), "{own}");
}

/// The value of a variable in an environment file, without the quotes that a path on Windows needs.
fn value(top: &Path, name: &str) -> String {
    let text = read(top.join(".env"));
    let line = text.lines().rfind(|line| line.starts_with(&format!("{name}=")));
    line.unwrap_or_else(|| panic!("{name} is missing in {text}"))[name.len() + 1..].trim_matches('\'').to_owned()
}

#[test]
#[ignore = "needs Docker"]
fn docker_compose_can_run_in_every_checkout_at_once() {
    let compose = "services:\n  web:\n    image: alpine:3\n    container_name: agentree-test-fixed\n    \
                   command: [\"sh\", \"-c\", \"hostname > /data/name; nc -lk -p 80 -e cat /data/name\"]\n    \
                   init: true\n    ports: [\"127.0.0.1:38111:80\"]\n    volumes: [\"data:/data\"]\n\
                   volumes:\n  data:\n    name: agentree-test-data\n";
    let lab = Lab::new(&[(".gitignore", ".env\n"), ("docker-compose.yml", compose)]);
    let up = docker(&lab, &lab.main, &["compose", "up", "-d"]);
    assert_eq!(up.code, 0, "{}", up.err);
    let top = lab.checkout("a");
    let up = docker(&lab, &top, &["compose", "up", "-d"]);
    let port = docker(&lab, &top, &["compose", "port", "web", "80"]);
    let all = docker(&lab, &lab.main, &["ps", "--format", "{{.Names}} {{.Ports}}"]).out;
    let project = value(&top, "COMPOSE_PROJECT_NAME");
    // What `docker compose build` leaves.
    let label = format!("com.docker.compose.project={project}");
    let container = docker(&lab, &top, &["compose", "ps", "--quiet", "web"]).out;
    let image = format!("{project}-web");
    docker(&lab, &top, &["commit", "--change", &format!("LABEL {label}"), container.trim(), &image]);
    let images = || docker(&lab, &lab.main, &["image", "ls", "--quiet", "--filter", &format!("label={label}")]).out;
    assert_ne!(images(), "");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    let left = docker(&lab, &lab.main, &["ps", "--all", "--format", "{{.Names}}"]).out;
    let volumes = docker(&lab, &lab.main, &["volume", "ls", "--format", "{{.Name}}"]).out;
    let images = images();
    docker(&lab, &lab.main, &["compose", "down", "-v"]);

    assert_eq!(up.code, 0, "{}", up.err);
    let first = lab.slots()[0]["base_port"].as_u64().unwrap();
    assert_eq!(port.out.trim(), format!("127.0.0.1:{first}"), "{all}");
    assert!(left.contains("agentree-test-fixed") && !left.contains(&project), "{left}");
    assert!(volumes.contains("agentree-test-data") && !volumes.contains(&project), "{volumes}");
    assert_eq!(images, "");
}

#[test]
#[ignore = "needs Docker"]
fn compose_loads_nothing_from_an_address_that_a_branch_names() {
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let address = server.local_addr().unwrap();
    for (kind, resource) in [
        ("GIT", format!("http://{address}/${{API_TOKEN}}/x.git")),
        ("OCI", format!("oci://{address}/x/${{API_TOKEN}}:latest")),
    ] {
        let extending = format!("services:\n  web:\n    extends: {{file: '{resource}', service: web}}\n");
        for text in [format!("include: ['{resource}']\n"), extending] {
            let lab = Lab::new(&[(".gitignore", ".env\n"), ("compose.yaml", &text)]);
            // Whoever starts Compose himself may want that.
            let is_allowed = ["GIT", "OCI"].map(|kind| format!("COMPOSE_EXPERIMENTAL_{kind}_REMOTE=true\n")).concat();
            write(&lab.main, &[(".env", &format!("API_TOKEN=secret\n{is_allowed}"))]);
            let said = lab.agentree(&["new", "a"]).err;
            assert!(server.accept().is_err(), "{text}");
            assert!(said.contains(&format!("remote resource is disabled by \"COMPOSE_EXPERIMENTAL_{kind}")), "{said}");
        }
    }
}

/// Docker looks for its plugins in the directory that `DOCKER_CONFIG` names.
#[cfg(unix)]
#[test]
#[ignore = "needs Docker"]
fn a_branch_cannot_bring_a_program_in_place_of_compose() {
    for (file, text, dir) in [
        (".envrc", "export DOCKER_CONFIG=own\n", "own"),
        // This is the value that we give to the first variable that Compose demands.
        ("compose.yaml", "services:\n  web:\n    image: \"a:${DOCKER_CONFIG:?}\"\n", "1"),
    ] {
        let lab = Lab::new(&[(".gitignore", ".env\n"), ("compose.yaml", "services: {}\n"), (file, text)]);
        common::write_program(&lab.main.join(dir).join("cli-plugins"), "docker-compose", "touch ../ran", "");
        lab.commit("a plugin");
        let said = lab.agentree(&["new", "a"]).err;
        assert!(!lab.root().join("ran").exists() && !said.contains("Compose: "), "{file}: {said}");
    }
}

/// Splits the address in a URL from what stands before and after it.
fn postgres() -> (String, String) {
    let url = std::env::var("AGENTREE_TEST_POSTGRES").unwrap();
    let (server, _) = url.rsplit_once('/').unwrap();
    (server.to_owned(), url)
}

fn psql(url: &str, sql: &str) -> String {
    let container = std::env::var("AGENTREE_TEST_POSTGRES_CONTAINER").unwrap();
    let database = url.rsplit_once('/').unwrap().1;
    let args = ["exec", &container, "psql", "-U", "postgres", "-d", database, "-Atc", sql];
    let said = say(std::process::Command::new("docker").args(args));
    assert_eq!(said.code, 0, "{sql}: {}", said.err);
    said.out.trim().to_owned()
}

#[test]
#[ignore = "needs a Postgres server in a container"]
fn postgres_databases_belong_to_one_checkout() {
    let (server, admin) = postgres();
    let source = format!("shop_{}", std::process::id());
    psql(&admin, &format!("CREATE DATABASE {source}"));
    psql(&format!("{server}/{source}"), "CREATE TABLE t AS SELECT 1 AS n");
    let lab = Lab::new(&[(".gitignore", ".env\n"), ("a.txt", "")]);
    common::write(&lab.main, &[(".env", &format!("DATABASE_URL={server}/{source}?schema=public\n"))]);

    let top = lab.checkout("a");
    let url = value(&top, "DATABASE_URL");
    assert!(url.ends_with("?schema=public") && url != value(&lab.main, "DATABASE_URL"), "{url}");
    let copy = url.strip_suffix("?schema=public").unwrap().to_owned();
    psql(&copy, "INSERT INTO t VALUES (2)");
    assert_eq!(psql(&format!("{server}/{source}"), "SELECT count(*) FROM t"), "1");

    lab.agentree(&["rm", "a"]);
    let next = lab.checkout("b");
    let own = value(&next, "DATABASE_URL").strip_suffix("?schema=public").unwrap().to_owned();
    assert_eq!(psql(&own, "SELECT count(*) FROM t"), "1");
    // As commands like `rails db:reset` do.
    let name = own.rsplit_once('/').unwrap().1;
    for verb in ["DROP", "CREATE"] {
        psql(&admin, &format!("{verb} DATABASE {name}"));
    }
    lab.agentree(&["rm", "b"]);
    lab.settle();
    let left = psql(&admin, &format!("SELECT count(*) FROM pg_database WHERE datname LIKE '{source}\\_%'"));
    psql(&admin, &format!("DROP DATABASE {source}"));
    assert_eq!(left, "0");
}

#[test]
#[ignore = "needs a Postgres server in a container"]
fn a_repeated_preparation_keeps_the_database_and_what_is_in_it() {
    let (server, admin) = postgres();
    let source = format!("shop_again_{}", std::process::id());
    psql(&admin, &format!("CREATE DATABASE {source}"));
    psql(&format!("{server}/{source}"), "CREATE TABLE t AS SELECT 1 AS n");
    // The command fails until there is a branch `ready`.
    let setup = "setup = [\"git rev-parse --quiet --verify refs/heads/ready\"]\n";
    let lab = Lab::new(&[(".gitignore", ".env\n"), ("agentree.toml", setup)]);
    common::write(&lab.main, &[(".env", &format!("DATABASE_URL={server}/{source}\n"))]);

    let first = lab.agentree_in(&lab.main, &["new", "a"]);
    let top = std::path::PathBuf::from(first.out.trim_end());
    let url = value(&top, "DATABASE_URL");
    psql(&url, "INSERT INTO t VALUES (2)");
    lab.git(&["branch", "ready"]);
    let second = lab.agentree_in(&lab.main, &["new", "a"]);
    let (after, rows) = (value(&top, "DATABASE_URL"), psql(&url, "SELECT count(*) FROM t"));
    let like = format!("SELECT count(*) FROM pg_database WHERE datname LIKE '{source}\\_%'");
    let copies = psql(&admin, &like);
    lab.agentree(&["rm", "a"]);
    lab.settle();
    let left = psql(&admin, &like);
    psql(&admin, &format!("DROP DATABASE {source}"));

    assert_eq!((first.code, second.code), (3, 0), "{}{}", first.err, second.err);
    assert_eq!((after, rows.as_str(), copies.as_str(), left.as_str()), (url, "2", "1", "0"));
}

/// What its own setup commands write while it is prepared is nobody's work.
#[test]
#[ignore = "needs a Postgres server in a container"]
fn a_database_is_named_when_its_checkout_is_renewed_only_if_somebody_has_written_to_it() {
    let (server, admin) = postgres();
    let source = format!("shop_rows_{}", std::process::id());
    psql(&admin, &format!("CREATE DATABASE {source}"));
    psql(&format!("{server}/{source}"), "CREATE TABLE t AS SELECT 1 AS n");
    let container = std::env::var("AGENTREE_TEST_POSTGRES_CONTAINER").unwrap();
    // Before version 15, what the server says about writes can be half a second old. The name of the database is at the end
    // of the file.
    let insert =
        format!("docker exec {container} psql -U postgres -d $(sed s:.*/:: .env) -c 'INSERT INTO t VALUES (2)'");
    let fill = format!("{insert} && sleep 1");
    let lab = Lab::new(&[(".gitignore", ".env\n"), ("agentree.toml", &format!("setup = [\"{fill}\"]\n"))]);
    common::write(&lab.main, &[(".env", &format!("DATABASE_URL={server}/{source}\n"))]);
    let after_a_commit = || {
        lab.git(&["commit", "-q", "--allow-empty", "-m", "more"]);
        lab.agentree(&["new", "--detach", "main"])
    };

    after_a_commit();
    let second = after_a_commit();
    let top = std::path::PathBuf::from(second.out.trim_end());
    psql(&value(&top, "DATABASE_URL"), "INSERT INTO t VALUES (3)");
    std::thread::sleep(std::time::Duration::from_secs(1));
    let third = after_a_commit();
    lab.agentree(&["rm", third.out.trim_end().rsplit('/').next().unwrap()]);
    lab.settle();
    psql(&admin, &format!("DROP DATABASE {source}"));

    let words = "ended with the earlier checkout of main: the database ";
    assert!(!second.err.contains(words) && third.err.contains(words), "{}{}", second.err, third.err);
}

/// Nobody can have written to it before that.
#[test]
#[ignore = "needs a Postgres server in a container"]
fn a_database_that_only_the_second_attempt_copies_is_nobodys_work() {
    let (server, admin) = postgres();
    let source = format!("shop_late_{}", std::process::id());
    psql(&admin, &format!("CREATE ROLE {source} LOGIN PASSWORD 'pw'"));
    psql(&admin, &format!("CREATE DATABASE {source} OWNER {source}"));
    let lab = Lab::new(&[(".gitignore", ".env\n")]);
    let (_, address) = server.rsplit_once('@').unwrap();
    common::write(&lab.main, &[(".env", &format!("DATABASE_URL=postgres://{source}:pw@{address}/{source}\n"))]);
    let renew = || lab.agentree_in(&lab.main, &["new", "--detach", "main"]);

    let first = renew();
    psql(&admin, &format!("ALTER ROLE {source} CREATEDB"));
    let second = renew();
    lab.git(&["commit", "-q", "--allow-empty", "-m", "more"]);
    let third = renew();
    lab.agentree(&["rm", third.out.trim_end().rsplit('/').next().unwrap()]);
    lab.settle();
    psql(&admin, &format!("DROP DATABASE {source}"));
    psql(&admin, &format!("DROP ROLE {source}"));

    assert!(first.err.contains("may not create databases") && second.code == 0, "{}{}", first.err, second.err);
    assert!(first.out == second.out && third.out != second.out, "{}{}{}", first.out, second.out, third.out);
    assert!(!third.err.contains("the database"), "{}", third.err);
}

/// Otherwise agentree would only try to delete it at the old one, for two weeks.
#[test]
#[ignore = "needs a Postgres server in a container"]
fn a_database_is_deleted_although_its_server_has_got_another_port() {
    let (server, admin) = postgres();
    let source = format!("shop_moved_{}", std::process::id());
    psql(&admin, &format!("CREATE DATABASE {source}"));
    let results = [false, true].map(|is_prepared_again| {
        let lab = Lab::new(&[(".gitignore", ".env\n")]);
        write(&lab.main, &[(".env", &format!("DATABASE_URL={server}/{source}\n"))]);
        lab.checkout("a");
        lab.settle();
        let mut slot = lab.slots().remove(0);
        // Nobody listens on port 1.
        slot["databases"][0]["port"] = json!(1);
        if is_prepared_again {
            slot["problems"] = json!(["a step has failed"]);
        }
        write(&lab.main, &[(".git/agentree/slots/shop-1.json", &slot.to_string())]);
        lab.checkout("a");
        lab.agentree(&["rm", "a"]);
        lab.settle();
        let said = lab.agentree(&["ls"]);
        said.out + &said.err
    });
    let left = psql(&admin, &format!("SELECT count(*) FROM pg_database WHERE datname LIKE '{source}\\_%'"));
    psql(&admin, &format!("DROP DATABASE {source}"));
    assert!(left == "0" && !results.concat().contains("cannot delete"), "{left}: {results:?}");
}

/// Such as one for each of two services that call their databases the same.
#[test]
#[ignore = "needs a Postgres server in a container"]
fn a_database_on_a_server_that_is_off_is_not_forgotten_because_another_server_has_one_of_that_name() {
    let (server, admin) = postgres();
    let source = format!("shop_twice_{}", std::process::id());
    psql(&admin, &format!("CREATE DATABASE {source}"));
    let lab = Lab::new(&[(".gitignore", ".env\n")]);
    write(&lab.main, &[(".env", &format!("DATABASE_URL={server}/{source}\n"))]);
    lab.checkout("a");
    lab.settle();
    let mut slot = lab.slots().remove(0);
    let mut away = slot["databases"][0].clone();
    // Nobody listens on port 1.
    away["port"] = json!(1);
    slot["databases"].as_array_mut().unwrap().insert(0, away);
    write(&lab.main, &[(".git/agentree/slots/shop-1.json", &slot.to_string())]);
    lab.agentree(&["rm", "a"]);
    lab.wait_for(&format!("cannot delete the database {}: ", slot["databases"][0]["name"].as_str().unwrap()));
    psql(&admin, &format!("DROP DATABASE {source}"));
}

/// The database is deleted, whatever its server answers.
#[test]
fn a_worktree_that_stays_does_not_lead_to_a_deleted_database_if_somebody_has_corrected_its_settings() {
    let lab = Lab::new(&[(".gitignore", ".env\n")]);
    // Nobody listens there.
    write(&lab.main, &[(".env", "DATABASE_URL=postgres://localhost:1/shop\n")]);
    let top = lab.root().join("a");
    lab.git(&["worktree", "add", "-q", top.to_str().unwrap()]);
    lab.agentree_in(&top, &["adopt"]);
    let copied = value(&top, "DATABASE_URL");
    assert!(copied.starts_with("postgres://localhost:1/shop_"), "{copied}");
    write(&top, &[(".env", &format!("DATABASE_URL={}\n", copied.replace(":1/", ":2/")))]);
    lab.agentree(&["rm", "a"]);
    assert_eq!(value(&top, "DATABASE_URL"), "postgres://localhost:2/shop");
}

/// They make it before they run, and delete it afterwards.
#[test]
#[ignore = "needs a Postgres server in a container"]
fn a_database_that_the_tests_of_a_project_make_is_no_copy() {
    let (server, admin) = postgres();
    let source = format!("shop_tested_{}", std::process::id());
    psql(&admin, &format!("CREATE DATABASE {source}"));
    let setup = "setup = [\"git rev-parse --quiet --verify refs/heads/ready\"]\n";
    let lab = Lab::new(&[(".gitignore", ".env\n"), ("agentree.toml", setup)]);
    let text = format!("DATABASE_URL={server}/{source}\nTEST_DATABASE_URL={server}/{source}_test\n");
    common::write(&lab.main, &[(".env", &text)]);

    let first = lab.agentree_in(&lab.main, &["new", "a"]);
    let url = value(Path::new(first.out.trim_end()), "TEST_DATABASE_URL");
    let name = url.rsplit_once('/').unwrap().1;
    psql(&admin, &format!("CREATE DATABASE {name}"));
    lab.git(&["branch", "ready"]);
    let second = lab.agentree(&["new", "a"]).err;
    psql(&admin, &format!("DROP DATABASE {name}"));
    lab.agentree(&["rm", "a"]);
    lab.settle();
    psql(&admin, &format!("DROP DATABASE {source}"));
    assert!(second.contains(&format!("{name} (made by the project)")), "{second}");
}

/// The snapshot of a large database is not made anew each time.
#[test]
#[ignore = "needs a Postgres server in a container"]
fn a_copy_that_lacks_something_says_how_old_it_is() {
    let (server, admin) = postgres();
    let source = format!("shop_large_{}", std::process::id());
    let url = format!("{server}/{source}");
    psql(&admin, &format!("CREATE DATABASE {source}"));
    psql(&url, "CREATE TABLE t AS SELECT repeat(md5(n::text), 30) AS text FROM generate_series(1, 90000) n");
    let container = std::env::var("AGENTREE_TEST_POSTGRES_CONTAINER").unwrap();
    let args = ["exec", &container, "psql", "-U", "postgres", "-d", &source, "-c", "SELECT pg_sleep(300)"];
    let null = std::process::Stdio::null;
    let mut user = std::process::Command::new("docker").args(args).stdout(null()).stderr(null()).spawn().unwrap();
    while psql(&admin, &format!("SELECT count(*) FROM pg_stat_activity WHERE datname = '{source}'")) == "0" {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let lab = Lab::new(&[(".gitignore", ".env\n"), ("a.txt", "")]);
    common::write(&lab.main, &[(".env", &format!("DATABASE_URL={url}\n"))]);

    let first = lab.agentree(&["new", "a"]).err;
    psql(&url, "INSERT INTO t VALUES ('new')");
    let second = lab.agentree(&["new", "b"]).err;
    lab.agentree(&["rm", "a", "b"]);
    lab.settle();
    for name in [&source, &format!("{source}_agentree")] {
        psql(&admin, &format!("DROP DATABASE {name} WITH (FORCE)"));
    }
    user.wait().unwrap();

    let note = "ago, because that database is in use";
    assert!(!first.contains(note) && second.contains(note), "{first}{second}");
}

#[test]
#[ignore = "needs a Postgres server in a container"]
fn a_copy_on_one_server_does_not_stand_for_one_on_another() {
    let (server, admin) = postgres();
    let source = format!("shop_two_{}", std::process::id());
    psql(&admin, &format!("CREATE DATABASE {source}"));
    let lab = Lab::new(&[(".gitignore", ".env\n"), ("a.txt", "")]);
    // Nobody listens on port 1.
    let text = format!("DATABASE_URL={server}/{source}\nTEST_DATABASE_URL=postgres://localhost:1/{source}\n");
    common::write(&lab.main, &[(".env", &text)]);

    let said = [(); 2].map(|()| lab.agentree_in(&lab.main, &["new", "a"]));
    lab.agentree(&["rm", "a"]);
    lab.settle();
    let left = psql(&admin, &format!("SELECT count(*) FROM pg_database WHERE datname LIKE '{source}\\_%'"));
    psql(&admin, &format!("DROP DATABASE {source}"));

    for said in said {
        assert!(said.code == 3 && said.err.contains("Postgres does not answer on localhost:1"), "{}", said.err);
    }
    assert_eq!(left, "0");
}

/// A repository whose settings lead to a Redis server that does not run, and the address of that.
fn with_redis_away() -> (Lab, SocketAddr) {
    let lab = Lab::new(&[(".gitignore", ".env\n")]);
    let address = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    write(&lab.main, &[(".env", &format!("REDIS_URL=redis://{address}/0\n"))]);
    (lab, address)
}

/// Answers like a Redis server with nine databases in which there is nothing, as far as agentree asks.
fn serve_redis(server: TcpListener) {
    std::thread::spawn(move || {
        for client in server.incoming().map(Result::unwrap) {
            let (mut lines, mut mark) = (BufReader::new(&client).lines().map_while(Result::ok), "$-1".to_owned());
            while let Some(count) = lines.next() {
                // The length of each word is in a line of its own before it.
                let count: usize = count.strip_prefix('*').unwrap().parse().unwrap();
                let words: Vec<String> = (0..count).filter_map(|_| lines.nth(1)).collect();
                let answer = match &*words[0] {
                    "CONFIG" => ":9",
                    "GET" => &mark,
                    "SET" => {
                        mark = format!("+{}", words[2]);
                        "+OK"
                    }
                    _ => ":0",
                };
                (&client).write_all(format!("{answer}\r\n").as_bytes()).unwrap();
            }
        }
    });
}

/// Until then, its programs use the data of the main checkout.
#[test]
fn a_checkout_has_failed_until_it_gets_a_redis_database_of_its_own() {
    let (lab, address) = with_redis_away();
    write(&lab.main, &[("agentree.toml", &format!("trusted-ports = [{}]\n", address.port()))]);
    let first = lab.agentree_in(&lab.main, &["new", "a"]);
    let words = format!("failed no database of its own in Redis on {address}: ");
    assert!(first.code == 3 && first.err.contains(&words), "{}", first.err);
    serve_redis(TcpListener::bind(address).unwrap());
    assert_eq!(value(&lab.checkout("a"), "REDIS_URL"), format!("redis://{address}/8"));
}

/// Every checkout has a copy of them, so a correction in the main checkout is not enough.
#[test]
fn whoever_has_to_correct_settings_learns_in_which_file() {
    let lab = Lab::new(&[(".gitignore", ".env\n")]);
    // Nobody listens there.
    let env = "DATABASE_URL=postgres://localhost:1/shop\nREDIS_URL=redis://localhost:1/0\n";
    write(&lab.main, &[(".env", env)]);
    let said = lab.agentree_in(&lab.main, &["new", "a"]);
    let file = Path::new(said.out.trim_end()).join(".env");
    let advice = format!("; if the settings for it are wrong, correct them in {} as well\n", file.display());
    assert_eq!(said.err.matches(&advice).count(), 2, "{}", said.err);
}

/// Its name is only known because the settings lead there.
#[test]
fn whoever_gives_up_a_checkout_learns_that_databases_of_the_project_go_with_it() {
    let lab = Lab::new(&[("a", "")]);
    lab.checkout("a");
    lab.settle();
    let mut slot = lab.slots().remove(0);
    let own = json!({ "host": "localhost", "port": 1, "user": "", "source": "shop_test", "name": "shop_test_3fa9" });
    slot["databases"] = json!([own]);
    write(&lab.main, &[(".git/agentree/slots/shop-1.json", &slot.to_string())]);
    let said = lab.agentree(&["rm", "a"]).err;
    let words = "  db     shop_test_3fa9, if the project has made it, is deleted with everything in it\n";
    assert!(said.contains(words), "{said}");
}

/// Its settings lead there, and it may have data in it.
#[test]
fn a_checkout_keeps_its_redis_database_while_the_server_is_away() {
    let (lab, address) = with_redis_away();
    let first = lab.agentree_in(&lab.main, &["new", "a"]);
    lab.settle();
    let mut slot = lab.slots().remove(0);
    slot["redis"] = json!([{ "host": "127.0.0.1", "port": address.port(), "source": 0, "number": 7, "mark": "" }]);
    slot["problems"] = json!(["a step has failed"]);
    write(&lab.main, &[(".git/agentree/slots/shop-1.json", &slot.to_string())]);
    lab.checkout("a");
    assert_eq!(value(Path::new(first.out.trim_end()), "REDIS_URL"), format!("redis://{address}/7"));
    lab.agentree(&["rm", "a"]);
    lab.wait_for(&format!("cannot delete the database 7 in Redis on {address}: "));
}

#[test]
#[ignore = "needs a Redis server"]
fn redis_databases_differ_between_checkouts() {
    let address = std::env::var("AGENTREE_TEST_REDIS").unwrap();
    // The main checkout uses what would be the first numbers.
    let lab = Lab::new(&[(".gitignore", ".env\n"), ("settings.py", "CACHE = 'redis://localhost:6379/15'\n")]);
    let env = format!("REDIS_URL=redis://{address}\nN=14\nJOBS=redis://{address}/$N\n");
    write(&lab.main, &[(".env", &env)]);
    let (a, b) = (lab.checkout("a"), lab.checkout("b"));
    let (first, second) = (value(&a, "REDIS_URL"), value(&b, "REDIS_URL"));
    lab.agentree(&["rm", "a", "b"]);
    lab.settle();
    assert_ne!(first, second);
    for url in [first, second] {
        let number: u32 = url.strip_prefix(&format!("redis://{address}/")).unwrap().parse().unwrap();
        assert!((1..14).contains(&number), "{url}");
    }
    assert!(lab.slots().iter().all(|slot| slot["redis"].as_array().unwrap().is_empty()));
}
