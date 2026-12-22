#!/usr/bin/env python3
"""Block containers that reach the host, and host session commands (guard-command.sh runs this).

A `docker run --privileged <image with /sbin/init>` took tty1 and ended the maintainer's desktop
session. Reads the command from stdin; exit 2 and one line on stderr when blocked.

Known limits, not solved here: an image whose default CMD is an init, commands inside a script
file, a runtime or path held in a variable, options hidden in a compose file, `ssh host cmd`, and
heredoc detection after a shift by a variable (`$((1<<n))`).
"""

import posixpath
import re
import sys

NAMESPACES = {"--pid", "--network", "--net", "--ipc", "--uts", "--userns", "--cgroupns"}
# Options of run/create/exec that take no value. Any other option consumes the next word, so that
# the scan stops at the image or container name.
LONG_FLAGS = set(
    "--detach --rm --interactive --tty --init --privileged --read-only --publish-all --no-healthcheck "
    "--oom-kill-disable --sig-proxy --quiet --replace --disable-content-trust --help --no-hosts --rmi "
    "--read-only-tmpfs --env-host --passwd --rootfs --no-deps --build --service-ports --use-aliases "
    "--remove-orphans --no-TTY --quiet-pull --latest --unsetenv-all --quiet-build".split()
)
SHORT_FLAGS = set("ditPqT")  # plus -l (--latest) for exec; for run it is --label
# Words that run the command after them: name -> options of theirs that take a value.
WRAPPERS = {
    "sudo": {"-u", "-g", "-h", "-p", "-C", "-D"}, "doas": {"-u", "-C"}, "nice": {"-n"},
    "timeout": {"-k", "-s", "--kill-after", "--signal"}, "env": {"-u", "-C"},
    "xargs": {"-n", "-I", "-P", "-d", "-L"}, "taskset": {"-c", "--cpu-list"},
    "ionice": {"-c", "-n", "-p"}, "flock": {"-w", "--timeout", "-E"},
    "systemd-run": {"-u", "--unit", "-p", "--property", "-E", "--setenv", "--description", "--slice"},
    "stdbuf": set(), "nohup": set(), "setsid": set(),
    "command": set(), "exec": set(), "time": set(), "then": set(), "do": set(), "else": set(),
    "if": set(), "elif": set(), "while": set(), "until": set(), "!": set(), "{": set(),
}
SHELLS = {"bash", "sh", "zsh", "dash"}
# systemctl verbs that only read; every other verb changes host state.
READ_VERBS = set(
    "status show cat help is-active is-enabled is-failed is-system-running get-default "
    "show-environment list-units list-unit-files list-timers list-sockets list-dependencies "
    "list-jobs".split()
)


class Blocked(Exception):
    pass


def parse(text, i=0, closer=None):
    """Split shell text into commands (lists of words), honouring quotes, comments and heredocs.

    Substitutions add their commands too. Returns (commands, index after the closer).
    """
    commands, words, word, heredocs = [], [], None, []

    def end_word():
        nonlocal word
        if word is not None:
            words.append(word)
            word = None

    def end_command():
        end_word()
        if words:
            commands.append(list(words))
            words.clear()

    def substitution(start, close):
        inner, after = parse(text, start, close)
        commands.extend(inner)
        return after

    depth = 0
    while i < len(text):
        c = text[i]
        if c == closer and not (c == ")" and depth):
            i += 1
            break
        if c == "\\":
            if text[i + 1 : i + 2] != "\n":
                word = (word or "") + text[i + 1 : i + 2]
            i += 2
        elif c == "'":
            end = text.find("'", i + 1)
            end = len(text) if end < 0 else end
            word = (word or "") + text[i + 1 : end]
            i = end + 1
        elif c == '"':
            word = word or ""
            i += 1
            while i < len(text) and text[i] != '"':
                if text[i] == "\\":
                    word += text[i + 1 : i + 2]
                    i += 2
                elif text.startswith("$(", i):
                    word += "$"  # keeps "$(pwd)/dev" from reading as /dev
                    i = substitution(i + 2, ")")
                elif text[i] == "`" and closer != "`":
                    word += "$"
                    i = substitution(i + 1, "`")
                else:
                    word += text[i]
                    i += 1
            i += 1
        elif text.startswith(("$(", "<(", ">("), i):
            word = (word or "") + "$"  # the substitution stays one word of this command
            i = substitution(i + 2, ")")
        elif c == "`" and closer != "`":
            word = (word or "") + "$"
            i = substitution(i + 1, "`")
        elif c == "#" and word is None:
            end = text.find("\n", i)
            i = len(text) if end < 0 else end
        elif text.startswith("<<<", i):
            end_word()
            i += 3
        elif text.startswith("<<", i):
            end_word()
            m = re.compile(r"<<-?[ \t]*\\?[\"']?([A-Za-z_][\w.-]*)[\"']?").match(text, i)
            if m:
                # A heredoc fed to a shell runs; any other is data.
                runs = is_shell(words)
                heredocs.append((m.group(1), runs))
            i = m.end() if m else i + 2
        elif c == "\n":
            end_word()
            piped = is_shell(words)  # cat <<EOF | bash
            end_command()
            i += 1
            for delimiter, runs in heredocs:
                body = []
                while i < len(text):
                    end = text.find("\n", i)
                    end = len(text) if end < 0 else end
                    line, i = text[i:end], end + 1
                    if line.strip() == delimiter:
                        break
                    body.append(line)
                if runs or piped:
                    commands.extend(parse("\n".join(body))[0])
            heredocs = []
        elif c in ";&|()":
            depth += {"(": 1, ")": -1}.get(c, 0)
            end_command()
            i += 1
        elif c in " \t\r<>":
            end_word()
            i += 1
        else:
            word = (word or "") + c
            i += 1
    end_command()
    return commands, i


def is_shell(words):
    words = unwrap(words)
    return bool(words) and posixpath.basename(words[0]) in SHELLS


def unwrap(words):
    """Drop leading assignments and wrappers such as sudo, timeout or nohup."""
    i = 0
    while i < len(words):
        name = posixpath.basename(words[i])
        if re.match(r"[A-Za-z_]\w*=", words[i]):
            i += 1
        elif name in WRAPPERS:
            i += 1
            options = []
            while i < len(words) and words[i].startswith("-") and words[i] != "-c" * (name == "flock"):
                options.append(words[i])
                i += 2 if words[i] in WRAPPERS[name] else 1
            # timeout DURATION, flock FILE, taskset MASK (unless -c gave the CPUs).
            if name in ("timeout", "flock") or (name == "taskset" and "-c" not in options):
                i += 1
        else:
            break
    return words[i:]


def skip_options(args, with_value):
    i = 0
    while i < len(args) and args[i].startswith("-"):
        i += 2 if args[i] in with_value else 1
    return args[i:]


def check_mount(source):
    if not source.startswith("/"):
        return
    path = "/" + posixpath.normpath(source).lstrip("/")
    roots = ("/dev", "/run", "/sys", "/proc", "/var/run")
    if (
        path == "/"
        or any(path == r or path.startswith(r + "/") for r in roots)
        or path.endswith(("docker.sock", "podman.sock"))
    ):
        raise Blocked(f"mounting the host's {path} in a container; mount a directory under your checkout")


def check_option(name, value):
    if name == "--privileged" and value not in ("false", "0"):
        raise Blocked("--privileged container; add one named capability with --cap-add=NAME instead")
    if name == "--cap-add" and value.upper() == "ALL":
        raise Blocked("--cap-add=ALL; add one named capability with --cap-add=NAME instead")
    if name == "--security-opt" and value.endswith("unconfined"):
        raise Blocked(f"--security-opt {value} removes confinement; keep the default profile")
    if name in NAMESPACES and value == "host":
        raise Blocked(f"{name}=host shares a host namespace; use the default, or -p 127.0.0.1:PORT:PORT")
    if name == "--device":
        raise Blocked("--device gives a container a host device; run without it, or report as not tested")
    if name in ("-v", "--volume"):
        source, colon, _ = value.partition(":")
        if colon:
            check_mount(source)
    if name == "--mount":
        fields = dict(f.partition("=")[::2] for f in value.split(","))
        source = fields.get("source", fields.get("src", ""))
        if fields.get("type", "volume") == "bind" or "volume-opt" in fields:
            check_mount(source)


def check_container(engine, args):
    args = skip_options(args, {"-H", "--host", "-c", "--context", "--config", "-l", "--log-level",
                               "--connection", "--url", "--root", "--runroot", "--cgroup-manager",
                               "--storage-driver", "--storage-opt", "--events-backend", "--tmpdir",
                               "--runtime", "--identity"})
    compose = engine.endswith("-compose")
    if args[:1] == ["container"]:
        args = args[1:]
    elif args[:1] == ["compose"]:
        compose, args = True, args[1:]
    if compose:
        args = skip_options(args, {"-f", "--file", "-p", "--project-name", "--profile",
                                   "--env-file", "--project-directory", "--ansi", "--progress",
                                   "--parallel"})
    if not args or args[0] not in ("run", "create", "exec"):
        return
    sub, args = args[0], args[1:]

    i, entrypoint = 0, None
    while i < len(args) and args[i].startswith("-") and args[i] != "--":
        arg = args[i]
        i += 1
        if arg.startswith("--"):
            name, eq, value = arg.partition("=")
            if not eq and name not in LONG_FLAGS:
                value = args[i] if i < len(args) else ""
                i += 1
        else:
            # A cluster such as -itv/a:/b: flags, then at most one option with its value.
            name, value = "", ""
            for n, letter in enumerate(arg[1:], 1):
                if letter not in SHORT_FLAGS and not (letter == "l" and sub == "exec"):
                    name, value = "-" + letter, arg[n + 1 :].removeprefix("=")
                    if not value:
                        value = args[i] if i < len(args) else ""
                        i += 1
                    break
        if name == "--entrypoint":
            entrypoint = value
        check_option(name, value)

    # Rootless Podman may boot an init (--systemd=always); Docker never.
    if engine.startswith("docker") and sub != "exec":
        rest = args[i:]
        rest = rest[1:] if rest[:1] == ["--"] else rest
        command = entrypoint or (rest[1] if len(rest) > 1 else "")
        if posixpath.basename(command) in ("init", "systemd"):
            raise Blocked("booting an init in Docker; use rootless `podman run --systemd=always`")


def check(words, depth=0):
    words = unwrap(words)
    if not words or depth > 3:
        return
    name, args = posixpath.basename(words[0]), words[1:]
    if words[0] == "-c":  # flock FILE -c 'command'
        run(" ".join(args), depth + 1)
    elif name == "find":
        for n, arg in enumerate(args):
            if arg in ("-exec", "-execdir"):
                check(args[n + 1 :], depth + 1)
    elif name in ("init", "telinit") and args[:1] in (["0"], ["6"]):
        raise Blocked(f"{name} {args[0]} stops the maintainer's machine; ask the maintainer to run it")
    elif name in SHELLS:
        for n, arg in enumerate(args):
            if re.fullmatch(r"-[a-z]*c[a-z]*", arg) and n + 1 < len(args):
                run(args[n + 1], depth + 1)
                break
    elif name == "eval":
        run(" ".join(args), depth + 1)
    elif name in ("docker", "podman", "docker-compose", "podman-compose"):
        check_container(name, args)
    elif name in ("loginctl", "chvt", "shutdown", "reboot", "poweroff", "halt"):
        raise Blocked(f"{name} acts on the maintainer's desktop session; ask the maintainer to run it")
    elif name == "systemctl":
        if any(a == "--root" or a.startswith("--root=") for a in args):
            return
        verb = skip_options(args, {"-t", "--type", "-p", "--property", "-H", "--host", "-M",
                                   "--machine", "-n", "--lines", "-o", "--output", "-s", "--signal"})
        if "--now" in args or (verb and verb[0] not in READ_VERBS):
            raise Blocked("systemctl changes host state; use status/show/cat, --root=DIR, or "
                          "`podman exec <container> systemctl`")


def run(text, depth=0):
    for words in parse(text)[0]:
        check(words, depth)


if __name__ == "__main__":
    try:
        run(sys.stdin.read())
    except Blocked as reason:
        print(reason, file=sys.stderr)
        sys.exit(2)
