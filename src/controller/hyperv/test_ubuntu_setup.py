"""Exercise guest decisions on Windows without touching the host package manager."""
import configparser
import io
import sys
import tempfile
import threading
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import MagicMock, Mock, call, patch

with patch.dict(sys.modules, {"pwd": Mock()}):
    import ubuntu_setup as setup
    import ubuntu_display as display


class UbuntuSetup(unittest.TestCase):
    def test_desktop_detection_does_not_need_a_live_display(self):
        with patch.dict("os.environ", clear=True), patch.object(setup, "installed", return_value=False):
            session = Mock()
            session.is_file.return_value = True
            for files in (([session],), ([], [session])):
                with patch.object(Path, "glob", side_effect=files):
                    self.assertEqual(setup.edition(), "desktop")
        with patch.object(Path, "glob", return_value=[]):
            with patch.object(setup, "installed", side_effect=lambda p: p == "ubuntu-desktop-minimal"):
                self.assertEqual(setup.edition(), "desktop")
            with patch.dict("os.environ", {"DISPLAY": ":0"}), patch.object(setup, "installed", return_value=False):
                self.assertEqual(setup.edition(), "headless")

    def exercise(self, kind, failed=None, gnome=False):
        self.actions = MagicMock()
        self.actions.edition.return_value = kind
        self.actions.UbuntuDisplay.supported.return_value = gnome
        if failed == "display":
            self.actions.UbuntuDisplay.return_value.setup.side_effect = RuntimeError("display failed")
        if failed:
            getattr(self.actions, failed).side_effect = RuntimeError("unavailable")
        self.actions.as_login.side_effect = lambda user, fn: fn()
        names = ("os", "login", "edition", "run", "install", "integrate", "as_login", "UbuntuDisplay",
                 "configure_terminal", "configure_pinyin", "install_chrome",
                 "configure_browser", "remove_firefox", "gpu_chrome")
        with patch.multiple(setup, **{n: getattr(self.actions, n) for n in names}):
            with redirect_stderr(io.StringIO()), redirect_stdout(io.StringIO()) as progress:
                setup.main()
                return progress.getvalue().splitlines()

    def test_no_graphics_or_browser_changes_on_server(self):
        self.assertEqual(self.exercise("headless", gnome=True),
                         ["headless packages", "headless integration", "headless complete"])
        self.actions.integrate.assert_called_once_with()
        self.actions.install.assert_called_once_with(
            "ca-certificates", "curl", "git", "bash-completion", "tmux", "unzip")
        self.actions.as_login.assert_not_called()
        self.actions.configure_pinyin.assert_not_called()
        self.actions.install_chrome.assert_not_called()
        self.actions.remove_firefox.assert_not_called()
        self.actions.UbuntuDisplay.supported.assert_not_called()
        self.actions.UbuntuDisplay.assert_not_called()

    def test_only_matching_gnome_guests_announce_a_ready_display(self):
        self.assertNotIn("desktop display", self.exercise("desktop"))
        self.actions.UbuntuDisplay.assert_not_called()
        progress = self.exercise("desktop", gnome=True)
        self.assertEqual(progress[1:5], ["desktop integration", "desktop display",
                                        "desktop display_ready", "desktop terminal"])
        self.actions.UbuntuDisplay.return_value.setup.assert_called_once_with()
        with self.assertRaises(SystemExit):
            self.exercise("desktop", failed="display", gnome=True)
        self.actions.configure_terminal.assert_called_once()
        self.actions.configure_pinyin.assert_called_once()

    def test_desktop_does_not_request_cjk_fonts(self):
        self.exercise("desktop")
        fonts = {name for request in self.actions.install.call_args_list
                 for name in request.args if name.startswith("fonts-")}
        self.assertEqual(fonts, {"fonts-jetbrains-mono", "fonts-noto-color-emoji"})

    def test_desktop_registers_intelligent_pinyin_for_the_managed_user(self):
        stages = self.exercise("desktop")
        self.assertIn("desktop pinyin", stages)
        packages = {name for request in self.actions.install.call_args_list for name in request.args}
        self.assertTrue({"ibus-libpinyin", "ibus-gtk3", "ibus-gtk4"} <= packages)
        self.actions.as_login.assert_any_call(self.actions.login.return_value, self.actions.configure_pinyin)
        self.actions.configure_pinyin.assert_called_once_with()

    def test_pinyin_preserves_layouts_order_and_existing_engine(self):
        pinyin = ("ibus", "libpinyin")
        self.assertEqual(setup.add_pinyin("@a(ss) []\n"), [("xkb", "us"), pinyin])
        current = [("xkb", "de"), ("ibus", "mozc-jp"), ("xkb", "us+intl")]
        self.assertEqual(setup.add_pinyin(repr(current)), current + [pinyin])
        self.assertIsNone(setup.add_pinyin(repr([pinyin] + current)))
        with self.assertRaises(ValueError):
            setup.add_pinyin("['unexpected']")

    def test_pinyin_sets_sources_before_first_login_and_verifies_the_write(self):
        with patch.object(setup, "os") as system, patch.object(setup, "run") as command, \
                patch.object(Path, "is_socket", return_value=False):
            system.getuid.return_value = 1000
            command.return_value.stdout = "@a(ss) []"
            with self.assertRaisesRegex(RuntimeError, "did not save"):
                setup.configure_pinyin()
            self.assertEqual(command.call_args_list[1].args, (
                "dbus-run-session", "--", "gsettings", "set",
                "org.gnome.desktop.input-sources", "sources",
                "[('xkb', 'us'), ('ibus', 'libpinyin')]",
            ))

    def test_desktop_requires_a_working_default_before_removing_firefox(self):
        result = self.exercise("desktop")
        self.assertEqual(result[-4:], ["desktop chrome", "desktop defaults",
                                      "desktop firefox", "desktop complete"])
        self.actions.configure_terminal.assert_called_once()
        self.actions.assert_has_calls([call.configure_browser(), call.remove_firefox()])
        for step in ("install_chrome", "configure_browser"):
            with self.assertRaises(RuntimeError):
                self.exercise("desktop", step)
            self.actions.remove_firefox.assert_not_called()

    def test_rules_are_applied_while_the_package_waits_for_its_devices(self):
        released = threading.Event()

        def install(*packages):
            self.assertIn("linux-cloud-tools-common", packages)
            self.assertTrue(released.wait(5))

        def command(*args):
            if args[-1].endswith("!hv_vss"):
                released.set()

        with patch.object(setup, "installed", return_value=False), \
                patch.object(Path, "is_file", return_value=True), \
                patch.object(setup, "install", side_effect=install), \
                patch.object(setup, "run", side_effect=command) as run:
            setup.install_integration_tools(["linux-tools-virtual"], ["kvp", "vss"])
        self.assertEqual(run.call_args_list, [
            call("udevadm", "control", "--reload"),
            call("udevadm", "trigger", "--action=add", "--settle",
                 "/sys/devices/virtual/misc/vmbus!hv_kvp"),
            call("udevadm", "trigger", "--action=add", "--settle",
                 "/sys/devices/virtual/misc/vmbus!hv_vss"),
        ])

    def test_in_use_firefox_is_never_removed(self):
        with patch.object(setup, "run", return_value=Mock(returncode=0)) as run:
            with self.assertRaises(RuntimeError):
                setup.remove_firefox()
            self.assertEqual(run.call_count, 1)
            self.assertEqual(run.call_args.args[0], "pgrep")

    def test_existing_ghostty_and_terminal_choices_are_untouched(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(Path, "home", return_value=Path(directory)):
            config = Path(directory) / ".config"
            ghostty = config / "ghostty"
            ghostty.mkdir(parents=True)
            (ghostty / "config").write_text("font-size = 16\n")
            (config / "xdg-terminals.list").write_text("other.desktop\n")
            with patch.object(Path, "is_file", return_value=True):
                setup.configure_terminal()
            self.assertFalse((ghostty / "config.ghostty").exists())
            self.assertEqual((ghostty / "config").read_text(), "font-size = 16\n")
            self.assertEqual((config / "xdg-terminals.list").read_text(), "other.desktop\n")



class UbuntuDisplayTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        tmp = Path(self.temp.name)
        paths = patch.multiple(display.UbuntuDisplay, root=tmp / "app",
                               config=tmp / "config", system=tmp)
        paths.start()
        self.addCleanup(paths.stop)
        self.run = Mock(return_value=Mock(returncode=4))
        self.vm = display.UbuntuDisplay(self.run, Mock(), ["apt-get"])

    def test_ubuntu_wayland_needs_both_target_files_and_transport_marker(self):
        files = {"wpl-hvsocket", "ubuntu.desktop", "gnome-shell", "gdm3"}
        with patch.object(Path, "read_text", return_value="ubuntu-gnome\n"):
            for missing in [None, *files]:
                with patch.object(Path, "is_file", lambda p: p.name in files - {missing}):
                    self.assertEqual(display.UbuntuDisplay.supported(), missing is None)
        with patch.object(Path, "is_file", return_value=True), \
                patch.object(Path, "read_text", return_value="other"):
            self.assertFalse(display.UbuntuDisplay.supported())

    def test_enhanced_bridge_uses_only_vm_socket_and_private_local_target(self):
        ini = configparser.ConfigParser()
        ini.read_string(self.vm.bridge_config("internal-credential"))
        self.assertEqual(ini["Server"]["Host"], "vsock://-1")
        self.assertEqual(ini["Server"]["Port"], "3389")
        self.assertEqual(ini["Target"]["Host"], "127.0.0.1")
        self.assertEqual(ini["Target"]["Port"], "33989")
        self.assertEqual(ini["Target"]["CertificatePolicy"], "pinned")
        self.assertTrue(ini["Channels"].getboolean("DisplayControl"))
        self.assertTrue(ini["Channels"].getboolean("AudioOutput"))
        for channel in ("AudioInput", "DeviceRedirection", "CameraRedirection", "VideoRedirection"):
            self.assertFalse(ini["Channels"].getboolean(channel))
        self.assertEqual(ini["Plugins"]["Required"], "wpldisplay")
        service = self.vm.service()
        self.assertIn("JoinsNamespaceOf=gnome-remote-desktop.service", service)
        self.assertIn("PrivateNetwork=yes", service)
        self.assertNotIn("internal-credential", service)

    def test_existing_remote_desktop_is_not_replaced(self):
        self.vm.unit.write_text("custom")
        with self.assertRaisesRegex(RuntimeError, "existing remote desktop"):
            self.vm.setup()
        self.vm.install.assert_not_called()
        self.assertEqual(self.vm.unit.read_text(), "custom")
        self.assertFalse(self.vm.owned.exists())

    def test_ready_retry_does_not_rebuild_or_interrupt_a_session(self):
        self.vm.config.mkdir()
        self.vm.owned.touch()
        self.vm.root.mkdir()
        (self.vm.root / "wpldisplay.c").write_text(self.vm.module_source())
        with patch.object(self.vm, "ready", return_value=True):
            self.vm.setup()
        self.vm.install.assert_not_called()
        self.run.assert_not_called()

    def test_ready_retry_stages_changed_module_without_restarting_or_reconfiguring(self):
        self.vm.config.mkdir()
        self.vm.owned.touch()
        self.vm.root.mkdir()
        (self.vm.root / "wpldisplay.c").write_text("previous module")
        with patch.object(self.vm, "ready", return_value=True), \
                patch.object(self.vm, "build") as build, patch.object(self.vm, "configure") as configure:
            self.vm.setup()
        build.assert_called_once_with()
        configure.assert_not_called()
        self.vm.install.assert_not_called()
        self.run.assert_not_called()

    def test_incomplete_configuration_keeps_the_listener_off_on_failure(self):
        self.vm.config.mkdir()
        self.vm.owned.touch()
        with patch.object(self.vm, "build"), patch.object(self.vm, "ready", return_value=False), \
                patch.object(self.vm, "configure", side_effect=RuntimeError("setup failed")):
            with self.assertRaisesRegex(RuntimeError, "setup failed"):
                self.vm.setup()
        self.run.assert_called_with("systemctl", "disable", "--now", self.vm.bridge,
                                    self.vm.grd, check=False)

    def test_private_namespace_required_before_enabling_remote_login(self):
        self.vm.config.mkdir()
        with patch.object(self.vm, "value", return_value="no"), \
                patch.object(display.os, "chown", create=True), \
                patch.object(Path, "chmod"):
            with self.assertRaisesRegex(RuntimeError, "private GNOME"):
                self.vm.configure(Mock(pw_gid=100))
        self.assertIn("PrivateNetwork=yes", self.vm.drop.read_text())
        self.assertEqual(self.run.call_args, call("systemctl", "daemon-reload"))
        self.assertFalse(any(c.args[0] == "grdctl" for c in self.run.call_args_list))

    def test_gpu_chrome_uses_the_same_desktop_id_without_overwriting_an_admin_entry(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            source = root / "usr/share/applications/google-chrome.desktop"
            source.parent.mkdir(parents=True)
            contents = ("[Desktop Entry]\nExec=/usr/bin/google-chrome-stable %U\n"
                        "[Desktop Action private]\nExec=/usr/bin/google-chrome-stable --incognito\n")
            source.write_text(contents)
            target = root / "usr/local/share/applications/google-chrome.desktop"
            setup.gpu_chrome(root)
            self.assertFalse(target.exists())
            launcher = root / "usr/local/libexec/wpl-gpu-chrome"
            launcher.parent.mkdir(parents=True)
            launcher.touch()
            setup.gpu_chrome(root)
            first = target.read_text()
            self.assertIn("Exec=/usr/local/libexec/wpl-gpu-chrome %U", first)
            self.assertIn("Exec=/usr/local/libexec/wpl-gpu-chrome --incognito", first)
            self.assertEqual(source.read_text(), contents)
            setup.gpu_chrome(root)
            self.assertEqual(first, target.read_text())
            target.write_text("local customization")
            setup.gpu_chrome(root)
            self.assertEqual(target.read_text(), "local customization")

    def test_gpu_payload_limits_software_rendering_to_handover(self):
        folder = Path(__file__).parent / "gpu"
        payload = (folder / "desktop.py").read_text() + "\n" + (folder / "install.py").read_text()
        env = {"__name__": "isolated"}
        with patch("os.umask"):
            exec(compile(payload, "gpu/install.py", "exec"), env)
        files = {}
        env["write"] = files.__setitem__
        env["gpu_chrome"] = Mock()
        env["desktop_integration"]()
        generator = files["/etc/systemd/user-generators/80-wpl-gpu"]
        self.assertIn("grep -qw wpl_gpu=1 /proc/cmdline || exit 0", generator)
        self.assertIn("gnome-remote-desktop-handover.service.d", generator)
        self.assertIn("GALLIUM_DRIVER=llvmpipe", generator)
        self.assertNotIn("gnome-shell.service", generator)
        launcher = files["/usr/local/libexec/wpl-gpu-chrome"]
        self.assertIn('grep -qw wpl_gpu=1 /proc/cmdline', launcher)
        self.assertIn('[ -c /dev/dxg ]', launcher)
        self.assertIn('set -- --ozone-platform=x11 "$@"', launcher)
        self.assertIn('exec /usr/bin/google-chrome-stable "$@"', launcher)
        env["gpu_chrome"].assert_called_once_with()

    def test_the_embedded_payload_runs_without_importing_files_from_disk(self):
        folder = Path(__file__).parent
        module = (folder / "wpldisplay.c").read_text()
        script = ("DISPLAY_SOURCE = r" + "'" * 3 + module + "'" * 3 + "\n"
                  + (folder / "gpu" / "desktop.py").read_text() + "\n"
                  + (folder / "ubuntu_display.py").read_text() + "\n"
                  + (folder / "ubuntu_setup.py").read_text())
        env = {"__name__": "isolated"}
        with patch.dict(sys.modules, {"pwd": Mock(), "ubuntu_display": None}):
            exec(compile(script, "ubuntu_setup.py", "exec"), env)
        self.assertEqual(env["DISPLAY_SOURCE"], module)
        self.assertEqual(env["UbuntuDisplay"].module_source(), module)
        self.assertIn("INFO_TYPE_LOGON_PLAIN_NOTIFY", module)
        self.assertIn("UbuntuDisplay", env)


if __name__ == "__main__":
    unittest.main()
