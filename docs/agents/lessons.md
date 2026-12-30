# Lessons: traps that cost us time

Each line is a real failure of this project. Read the part that touches your task. Add a line when a trap costs more than one
hour, and remove a line when a script or a hook makes it impossible.

## The machine

- **A container with `--privileged` and an init can take the terminal of the host and end its session.** The rules are in [`sub-agent-brief.md`](sub-agent-brief.md).
- **The disk fills up.** The `target/` of one clone takes 30 to 70 GB. Delete it when its pull request is merged. Above about
  85 %, builds and the etcd of kind fail with errors that look like product bugs.
- **Do not build beside a measurement or an e2e run.** A load of 50 to 100 gives false failures.
- **`/tmp` is empty after a reboot.** Put a clone in the home directory.

## Tests and CI

- **Full CI takes about 35 minutes.** Run the same checks locally first: format, clippy, the tests of the crates that you touched, the
  fuzz target of a parser that you touched, and the scripts of the changed area.
- **Most CI failures of our own came from tight time limits.** Run a new test with a time limit 20 times on 2 CPUs
  (`taskset -c 0,1`) before the push.
- **e2e runs are serial on one machine.** `scripts/e2e*.sh` use fixed ports and one kubeconfig. Always set `CLUSTER=`. The cluster
  `mimic-e2e` belongs to the maintainer.
- **A used cluster hides errors.** Before you trust an order of e2e sections, run once on a new cluster.
- **Fake secrets in tests** belong in Rust test files only (gitleaks accepts these). Never print one in an assert message:
  CodeQL reports it.
- **Fuzzing writes into the directory of its corpus.** Do not give `fuzz/seeds/` as the corpus. We once committed 465 files.
- **A new path for inbound connections must pass the PRX suites with it on.** The mesh receiver had only its own tests, and lost
  resets, keepalive and access lines. `scripts/test-mesh-receiver.sh` does it for the receiver.
- **Known flakes:** the load job `adm_61` (#809). Read the log before you run a job again, and run it again once only.

- **A key in Valkey that a caller can create needs a limit for each namespace,** with a test against
  `MIMIC_STORE_MAX_DEPLOYMENTS`. A limit for each deployment is not sufficient.
- **A new client of the sidecar needs one test with the binary.** The tests in process pass also when `main.rs` never starts it.

## Shell

- **A pipe hides the exit status.** Never `check | tail && git push`. Write the output to a file, keep `$?`, then push.
- **`pgrep -f <text>` finds its own shell.** A loop that waits on it never ends. Chain the steps in one command, with a `timeout`.
- **A loop that waits for one text** hangs if the task ends in another way. Also stop on the end of the task.
- **A test with a paused clock needs a `now` that moves,** and one case where only a timer wakes the loop. Without them, two
  properties of the status writers had no test (#1038). Remove each property one time to see a test fail.
- **With `pipefail`, `long command | grep -q` fails** when it finds the text, because the writer gets SIGPIPE. Use `grep -c`.

## Git and GitHub

- **Stage files by name.** `git add -A` committed core dumps after a full disk.
- **A pull request that conflicts with `main` gets no CI.** `ship.sh` then waits for nothing. Check `mergeable` first.
- **Each new commit needs a new `APPROVE`,** also a merge of `main`. Collect small corrections and push once.
- **Do not delete the branch of a pull request on which another one is based:** GitHub closes the second one.
- **Parallel branches collide** in `docs/SPEC.md` and `CHANGELOG.md`, and on criterion IDs. Reserve the IDs in the brief.
- **The dry run of a release refuses to start** until the CI of `main` is green on the same commit.

## Agents

- **"Done, tests green" is not a proof.** Look for the changed line in the pushed branch. Ask what was not tested.
- **A reviewer who runs the thing finds more.** The best findings came from a review that ran the example, and from a new agent
  that had only the link of the repository. Do this before each release.
- **A resumed agent has a large context and is expensive.** For a new task, start a new agent with a short brief.
- **A usage limit stops all agents at once.** Push often and keep the handover current. After the reset, check the real state on
  GitHub before you start again.
- **Agents share one scratch directory.** Give each one its own subdirectory: two agents overwrote the scripts of each other.

## Product traps

- **"All containers are healthy" does not mean that the mock is active.** Do the check of step 5 in the page
  [Docker Compose](../wiki/Docker-Compose.md). Causes that we found: a wrong name (#891), a late Valkey (#896), no mode yet (#900).
- **After a restart of the Docker daemon, no order of start exists.** Do `docker compose restart` before you trust a mock.
- **Rootless Podman** starts no container after a reboot, and cannot replace a holder while other containers use its network.
- **A rollout of the controller** let some pods start without a sidecar (#881). Measure it again after each change of the
  webhook or of its readiness.
- **Remove the redirect rules before the ports are free.** Another process could take the ports of the sidecar on a VM (#867).
