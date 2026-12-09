"""Tests for session identity and socket routing in site/bin/herdr-slurm.

The Rust binary treats a CLI `--session` flag and the HERDR_SESSION environment
variable as opposites: `--session` sets an "explicit session" flag that makes
herdr ignore HERDR_SOCKET_PATH and look under the shared config directory
instead (src/server/socket_paths.rs, src/session.rs). The wrapper deliberately
puts sockets on node-local /tmp, so it must translate the flag into the
environment form or cross-node remote attach targets a socket that is not there.

Kept to unittest and 3.6-compatible syntax: `just test` runs these with the
system python3, which is 3.6 on NERSC login nodes.
"""

import os
import shutil
import stat
import subprocess
import tempfile
import unittest

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
WRAPPER = os.path.join(REPO, "site", "bin", "herdr-slurm")
LS = os.path.join(REPO, "site", "bin", "herdr-ls")
LIB = os.path.join(REPO, "site", "lib", "herdr-site.sh")
H = os.path.join(REPO, "site", "bin", "h")


def make_running_server_stub(directory):
    """Stand in for a herdr binary whose server is up, for `herdr-ls` probes."""
    path = os.path.join(directory, "herdr-running-stub")
    with open(path, "w") as handle:
        handle.write(
            "#!/bin/bash\n"
            'if [[ "$1 $2" == "status server" ]]; then\n'
            '  printf "status: running\\nprotocol: 20\\nsocket: /probe/sock\\n"\n'
            "fi\n"
        )
    os.chmod(path, os.stat(path).st_mode | stat.S_IEXEC)
    return path


def make_fork_bin_stub(directory):
    """Stand in for the herdr binary and report argv plus the env that matters."""
    path = os.path.join(directory, "herdr-stub")
    with open(path, "w") as handle:
        handle.write(
            "#!/bin/bash\n"
            'printf "ARGV:%s\\n" "$*"\n'
            'printf "SESSION:%s\\n" "${HERDR_SESSION:-}"\n'
            'printf "SOCKET:%s\\n" "${HERDR_SOCKET_PATH:-}"\n'
        )
    os.chmod(path, os.stat(path).st_mode | stat.S_IEXEC)
    return path


class WrapperSessionRoutingTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="herdr-session-test.")
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.home = os.path.join(self.tmp, "home")
        os.makedirs(self.home)
        self.fork_bin = make_fork_bin_stub(self.tmp)

    def run_wrapper(self, args, session_env=None):
        env = dict(os.environ)
        # Ambient herdr state leaks into every shell inside a session.
        for name in list(env):
            if name.startswith("HERDR"):
                del env[name]
        env["HOME"] = self.home
        env["TMPDIR"] = self.tmp
        env["HERDR_SITE_ENV"] = "/nonexistent/site.env"
        env["HERDR_SITE_FORK_BIN"] = self.fork_bin
        if session_env is not None:
            env["HERDR_SESSION"] = session_env
        proc = subprocess.run(
            [WRAPPER] + args,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            universal_newlines=True,
            env=env,
            cwd=REPO,
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        return proc.stdout

    def test_cli_session_flag_is_translated_to_the_environment_form(self):
        # The remote bridge always invokes `<herdr> --session NAME
        # remote-client-bridge` (src/remote/attach.rs). Passing that flag
        # through would make herdr ignore the node-local socket override.
        out = self.run_wrapper(["--session", "agents", "remote-client-bridge"])
        self.assertIn("SESSION:agents", out)
        self.assertIn("ARGV:remote-client-bridge", out)
        self.assertNotIn("--session", out)

    def test_joined_session_flag_is_translated_too(self):
        out = self.run_wrapper(["--session=agents", "remote-client-bridge"])
        self.assertIn("SESSION:agents", out)
        self.assertIn("ARGV:remote-client-bridge", out)
        self.assertNotIn("--session", out)

    def test_bare_launch_still_defaults_to_the_node_session(self):
        out = self.run_wrapper([])
        self.assertIn("SESSION:slurm-", out)

    def test_environment_session_is_preserved_when_no_flag_is_given(self):
        out = self.run_wrapper(["status"], session_env="from-env")
        self.assertIn("SESSION:from-env", out)
        self.assertIn("ARGV:status", out)

    def test_remaining_arguments_keep_their_order(self):
        out = self.run_wrapper(["--session", "agents", "api", "ping", "--json"])
        self.assertIn("ARGV:api ping --json", out)

    def test_socket_stays_node_local_when_a_session_flag_is_given(self):
        out = self.run_wrapper(["--session", "agents", "remote-client-bridge"])
        for line in out.split("\n"):
            if line.startswith("SOCKET:"):
                self.assertIn(self.tmp, line)
                break
        else:
            self.fail("no SOCKET line in:\n" + out)

class LocalListingIdentityTest(unittest.TestCase):
    """`herdr ls` must not invent a session name.

    The server cannot report which session it runs: the `session` field of
    `herdr status --json` is filled in from the asking client's environment
    (src/cli/status.rs), so it echoes the caller. herdr-slurm therefore records
    the name beside the node-local socket, and herdr-ls reads that record.
    """

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="herdr-ls-test.")
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.home = os.path.join(self.tmp, "home")
        os.makedirs(self.home)
        self.stub = make_running_server_stub(self.tmp)
        self.host = subprocess.check_output(
            ["hostname", "-s"], universal_newlines=True
        ).strip()
        self.runtime = os.path.join(
            self.tmp, "herdr-slurm-%s-%s" % (os.environ["USER"], self.host)
        )
        os.makedirs(self.runtime)

    def record_session(self, name):
        with open(os.path.join(self.runtime, "session.name"), "w") as handle:
            handle.write(name + "\n")

    def run_ls(self):
        env = dict(os.environ)
        for key in list(env):
            if key.startswith("HERDR"):
                del env[key]
        env["HOME"] = self.home
        env["TMPDIR"] = self.tmp
        env["HERDR_SITE_ENV"] = "/nonexistent/site.env"
        env["HERDR_SITE_FORK_BIN"] = self.stub
        env["HERDR_SITE_STOCK_BIN"] = "/nonexistent/herdr-bin"
        proc = subprocess.run(
            [LS, "--local"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            universal_newlines=True,
            env=env,
            cwd=REPO,
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        return proc.stdout

    def test_recorded_session_name_is_reported(self):
        self.record_session("agents")
        out = self.run_ls()
        self.assertIn("agents", out)
        self.assertNotIn("slurm-" + self.host, out)

    def test_missing_record_reports_unknown_rather_than_a_guess(self):
        out = self.run_ls()
        self.assertIn("UNKNOWN", out)
        self.assertNotIn("slurm-" + self.host, out)

class SessionNameResolutionTest(unittest.TestCase):
    """herdr_site_local_session_name resolves identity without ever guessing.

    Order: the record herdr-slurm wrote beside the socket, then the server
    process's own environment (authoritative -- it is what decides the server's
    data directory), then UNKNOWN.
    """

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="herdr-name-test.")
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.runtime = os.path.join(
            self.tmp,
            "herdr-slurm-%s-%s"
            % (
                os.environ["USER"],
                subprocess.check_output(
                    ["hostname", "-s"], universal_newlines=True
                ).strip(),
            ),
        )
        os.makedirs(self.runtime)

    def resolve(self, pid_override="", script_extra=""):
        script = '. "%s"\n' % LIB
        if pid_override:
            script += "herdr_site_server_pid() { printf '%%s\\n' %s; }\n" % pid_override
        else:
            script += "herdr_site_server_pid() { :; }\n"
        script += script_extra
        script += "herdr_site_local_session_name\n"
        env = dict(os.environ)
        for key in list(env):
            if key.startswith("HERDR_SITE"):
                del env[key]
        env["TMPDIR"] = self.tmp
        env["HERDR_SITE_ENV"] = "/nonexistent/site.env"
        proc = subprocess.run(
            ["bash", "-c", script],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            universal_newlines=True, env=env, cwd=REPO,
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        return proc.stdout.strip()

    def test_the_recorded_name_is_used_when_present(self):
        with open(os.path.join(self.runtime, "session.name"), "w") as handle:
            handle.write("from-record\n")
        self.assertEqual(self.resolve(), "from-record")

    def test_server_environment_recovers_a_name_with_no_record(self):
        # A server started before the record existed, or outside the wrapper.
        proc = subprocess.Popen(
            ["sleep", "60"], env={"HERDR_SESSION": "from-proc", "PATH": os.environ["PATH"]}
        )
        self.addCleanup(proc.kill)
        self.assertEqual(self.resolve(pid_override=str(proc.pid)), "from-proc")

    def test_unknown_when_there_is_no_record_and_no_server(self):
        self.assertEqual(self.resolve(), "UNKNOWN")

class AttachCommandTest(unittest.TestCase):
    """`h attach` routes to the one live session, wherever it is.

    It never creates: starting a server for a session that is live elsewhere,
    or that nobody asked for, is what produces two servers writing one
    session.json on shared home.
    """

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="herdr-attach-test.")
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.home = os.path.join(self.tmp, "home")
        os.makedirs(os.path.join(self.home, ".config", "herdr", "sessions"))

    def stub_herdr(self, ls_rows):
        """A `herdr` on PATH: prints fixed `ls` output, echoes anything else.

        Rows go through a data file so real tabs survive; printf %s would emit
        the escape sequences literally and load_live would parse nothing.
        """
        data = os.path.join(self.tmp, "ls-rows")
        with open(data, "w") as handle:
            handle.write(ls_rows)
        path = os.path.join(self.tmp, "herdr")
        with open(path, "w") as handle:
            handle.write(
                "#!/bin/bash\n"
                'if [[ "$1" == "ls" ]]; then\n'
                '  cat %s\n'
                "  exit 0\n"
                "fi\n"
                'printf "INVOKED:%%s\\n" "$*"\n' % data
            )
        os.chmod(path, os.stat(path).st_mode | stat.S_IEXEC)
        return path

    def run_h(self, args, ls_rows=""):
        self.stub_herdr(ls_rows)
        env = dict(os.environ)
        for key in list(env):
            if key.startswith("HERDR"):
                del env[key]
        env["HOME"] = self.home
        env["PATH"] = self.tmp + os.pathsep + env["PATH"]
        return subprocess.run(
            [H] + args,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            universal_newlines=True, env=env, cwd=REPO,
        )

    def test_attaches_to_the_single_live_session_on_another_node(self):
        rows = "login09\tresearch\tslurm\t20\t/tmp/s\n"
        proc = self.run_h(["attach"], rows)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn("--remote login09", proc.stdout)
        self.assertIn("--session research", proc.stdout)

    def test_refuses_when_nothing_is_live(self):
        proc = self.run_h(["attach"], "")
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("no live session", proc.stderr)

    def test_refuses_when_more_than_one_session_is_live(self):
        rows = "login09\tresearch\tslurm\t20\t/tmp/a\nlogin12\tagents\tslurm\t20\t/tmp/b\n"
        proc = self.run_h(["attach"], rows)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("research", proc.stderr)
        self.assertIn("agents", proc.stderr)

    def test_refuses_to_route_at_an_unknown_identity(self):
        # UNKNOWN is not a session name. Routing at it would send a remote
        # attach at a session that does not exist; say where the server is
        # instead and let the user reach it directly.
        rows = "login09\tUNKNOWN\tslurm\t20\t/tmp/s\n"
        proc = self.run_h(["attach"], rows)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("login09", proc.stderr)
        self.assertNotIn("INVOKED:", proc.stdout)

if __name__ == "__main__":
    unittest.main()
