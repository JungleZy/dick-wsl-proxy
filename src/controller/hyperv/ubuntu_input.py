"""Desktop input setup. All downloads, deployments and writes run as the login user."""
import ast
import configparser
import hashlib
import io
import os
import re
import shutil
import tempfile
import zipfile
from pathlib import Path, PurePosixPath


class UbuntuInput:
    packages = (
        "fcitx5", "fcitx5-modules", "fcitx5-config-qt", "fcitx5-frontend-gtk3",
        "fcitx5-frontend-gtk4", "fcitx5-frontend-qt5", "fcitx5-frontend-qt6",
        "fcitx5-rime", "librime-plugin-lua", "librime-bin", "im-config",
        "libglib2.0-bin", "gsettings-desktop-schemas", "dbus-daemon",
    )
    revision = "1b6b7d8f02889df9a7fb17e6597bcb4b3835c8f9"
    # Pin the deployed bytes (including Lua), independent of ZIP compression.
    digest = "e54c2aabb6c0588391991bc0e6bea7864d629cb99b53f503bcc579126d4c33ef"
    assets = {
        "LICENSE", "default.yaml", "custom_phrase.txt", "symbols_v.yaml", "symbols_caps_v.yaml",
        "rime_ice.dict.yaml", "rime_ice.schema.yaml", "radical_pinyin.dict.yaml",
        "radical_pinyin.schema.yaml", "melt_eng.dict.yaml", "melt_eng.schema.yaml",
    }
    environment = dict(XMODIFIERS="@im=fcitx", GTK_IM_MODULE="fcitx",
                       QT_IM_MODULE="fcitx", SDL_IM_MODULE="fcitx")
    unit = "app-org.fcitx.Fcitx5@autostart.service"

    def __init__(self, run):
        self.run = run
        self.home = Path.home()
        self.config = self.home / ".config"
        self.rime = self.home / ".local/share/fcitx5/rime"
        self.backup = None

    @classmethod
    def unpack(cls, archive, stage):
        prefix = f"rime-ice-{cls.revision}/"
        with zipfile.ZipFile(archive) as src:
            entries = src.infolist()
            if (src.comment != cls.revision.encode() or len(entries) > 1024
                    or sum(item.file_size for item in entries) > 96 * 1024**2):
                raise ValueError("unexpected Rime archive")
            digests = {}
            for entry in entries:
                name = entry.filename.removeprefix(prefix)
                if (name == entry.filename or "\\" in name or name.startswith("/")
                        or ".." in PurePosixPath(name).parts):
                    raise ValueError("invalid Rime path")
                if entry.is_dir() or not (name in cls.assets or name.startswith(
                        ("cn_dicts/", "en_dicts/", "opencc/", "lua/"))):
                    continue
                data = src.read(entry)
                dest = stage / name
                dest.parent.mkdir(parents=True, exist_ok=True)
                with dest.open("xb") as stream:
                    stream.write(data)
                digests[name] = hashlib.sha256(data).digest()
            manifest = b"".join(n.encode() + b"\0" + digests[n] for n in sorted(digests))
            if hashlib.sha256(manifest).hexdigest() != cls.digest:
                raise ValueError("Rime Ice integrity check failed")

    def snapshot(self):
        if self.backup is None:
            folder = self.home / ".local/state/wsl-proxy/ubuntu-input"
            folder.mkdir(parents=True, exist_ok=True)
            self.backup = Path(tempfile.mkdtemp(dir=folder, prefix="before-"))
        return self.backup

    def put(self, path, data):
        if path.is_symlink() or path.parent.resolve() != path.parent:
            raise ValueError("refusing to replace linked input settings")
        if path.exists():
            if path.read_bytes() == data:
                return
            saved = self.snapshot() / path.relative_to(self.home)
            saved.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(path, saved)
        path.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as output:
            output.write(data)
        os.replace(output.name, path)

    @staticmethod
    def built(folder):
        build = folder / "build"
        return (all((build / name).is_file() and (build / name).stat().st_size for name in (
            "default.yaml", "rime_ice.schema.yaml", "rime_ice.table.bin", "rime_ice.prism.bin",
            "melt_eng.table.bin", "radical_pinyin.table.bin"))
            and (folder / "lua/date_translator.lua").is_file()
            and re.search(r'\bschema:\s*"?rime_ice"?\s*(?:[},]|$)',
                          (build / "default.yaml").read_text(), re.MULTILINE) is not None)

    def existing_sources(self, stage):
        # The deployer rebuilds *all* selected schemas. Make their source
        # files available without exporting dictionaries or following links.
        if not self.rime.is_dir():
            return
        for root, dirs, files in os.walk(self.rime):
            dirs[:] = [d for d in dirs if d not in ("build", "sync")
                       and not d.startswith(".") and ".userdb" not in d]
            for name in files:
                path = Path(root) / name
                if (not name.endswith((".yaml", ".txt", ".lua", ".json", ".ocd2"))
                        or path.is_symlink() or not path.is_file()):
                    continue
                dest = stage / path.relative_to(self.rime)
                if not dest.exists() or name == "custom_phrase.txt":
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(path, dest)

    def deploy(self, work):
        if self.rime.is_symlink():
            raise ValueError("linked Rime directory")
        if self.built(self.rime):
            # Retain an existing working installation, even if it was installed
            # manually. Never replace a live LevelDB or a user's learned words.
            user = self.rime / "user.yaml"
            if user.is_file() and re.search(
                    r'previously_selected_schema:\s*"?rime_ice"?\s*$', user.read_text(), re.M):
                return
            stage = work / "select"
            stage.mkdir()
            if user.exists():
                shutil.copyfile(user, stage / user.name)
            self.run("rime_deployer", "--set-active-schema", "rime_ice", cwd=stage)
            self.put(user, (stage / user.name).read_bytes())
            return

        archive = work / "ice.zip"
        self.run("curl", "--fail", "--silent", "--show-error", "--location",
                 "--proto", "=https", "--max-filesize", str(32 * 1024**2),
                 "--connect-timeout", "20", "--max-time", "180", "--retry", "2",
                 "-o", archive, f"https://codeload.github.com/iDvel/rime-ice/zip/{self.revision}")
        stage = work / "rime"
        stage.mkdir()
        self.unpack(archive, stage)
        # Merge schema preferences using librime itself. Compile before changing
        # the user's engine, and publish only the files supplied or built here.
        assets = [p for p in stage.rglob("*") if p.is_file()]
        self.existing_sources(stage)
        custom = stage / "default.custom.yaml"
        if custom.exists():
            self.run("rime_deployer", "--add-schema", "rime_ice", cwd=stage)
        else:
            custom.write_text("patch:\n  schema_list:\n    - schema: rime_ice\n")
        (stage / "build").mkdir()
        self.run("rime_deployer", "--build", stage, "/usr/share/rime-data", stage / "build",
                 cwd=stage)
        self.run("rime_deployer", "--set-active-schema", "rime_ice", cwd=stage)
        if not self.built(stage):
            raise RuntimeError("Rime Ice deployment incomplete")
        if not self.rime.exists():
            self.rime.parent.mkdir(parents=True, exist_ok=True)
            os.replace(stage, self.rime)
        else:
            for path in [*assets, *sorted((stage / "build").iterdir()), custom, stage / "user.yaml"]:
                if path.is_file() and path.name != "LICENSE":
                    self.put(self.rime / path.relative_to(stage), path.read_bytes())

    @staticmethod
    def sources(text):
        items = ast.literal_eval(text.strip().removeprefix("@a(ss) "))
        if not isinstance(items, list) or not all(
                isinstance(item, tuple) and len(item) == 2
                and all(isinstance(part, str) for part in item) for item in items):
            raise ValueError("unexpected GNOME input sources")
        return items

    def keyboards(self, session):
        key = "org.gnome.desktop.input-sources"
        prefix = [] if session else ["dbus-run-session", "--"]
        for field in ("sources", "mru-sources"):
            previous = self.sources(self.run("gsettings", "get", key, field, capture=True).stdout)
            desired = [item for item in previous if item != ("ibus", "libpinyin")]
            if field == "sources":
                layout = next((v for k, v in desired if k == "xkb"), "us")
                if ("xkb", layout) not in desired:
                    desired.insert(0, ("xkb", layout))
            if desired != previous:
                (self.snapshot() / field).write_text(repr(previous))
                self.run(*prefix, "gsettings", "set", key, field, repr(desired))
                if self.sources(self.run("gsettings", "get", key, field, capture=True).stdout) != desired:
                    raise RuntimeError("GNOME did not save input sources")
        return layout

    def configure_group(self, layout):
        for name in ("profile", "config"):
            path = self.config / "fcitx5" / name
            ini = configparser.ConfigParser(interpolation=None)
            ini.optionxform = str
            if path.is_file():
                ini.read_string(path.read_text())
            if name == "config":
                if ini.get("Behavior", "ActiveByDefault", fallback="") == "True":
                    continue
                if not ini.has_section("Behavior"):
                    ini.add_section("Behavior")
                ini["Behavior"]["ActiveByDefault"] = "True"
            else:
                if "Groups/0" not in ini:
                    ini["Groups/0"] = {"Name": "Default", "Default Layout": layout.split("+")[0]}
                    ini["GroupOrder"] = {"0": "Default"}
                first = ini.get("GroupOrder", "0", fallback=ini["Groups/0"]["Name"])
                group = next(g for g in ini if re.fullmatch(r"Groups/\d+", g)
                             and ini[g].get("Name") == first)
                sections = sorted((s for s in ini if re.fullmatch(group + r"/Items/\d+", s)),
                                  key=lambda s: int(s.rsplit("/", 1)[1]))
                items = [dict(ini[s]) for s in sections]
                keyboard = any(item["Name"].startswith("keyboard-") for item in items)
                rime = any(item["Name"] == "rime" for item in items)
                # Fcitx writes comments back on exit. Leave working files intact.
                if keyboard and rime and ini[group].get("DefaultIM") == "rime":
                    continue
                ini[group]["DefaultIM"] = "rime"
                if not keyboard:
                    items.insert(0, {"Name": "keyboard-" + layout.replace("+", "-"), "Layout": ""})
                if not rime:
                    items.append({"Name": "rime", "Layout": ""})
                for section in sections:
                    ini.remove_section(section)
                for i, item in enumerate(items):
                    ini[f"{group}/Items/{i}"] = item
            out = io.StringIO()
            ini.write(out, space_around_delimiters=False)
            self.put(path, out.getvalue().encode())

    def configure(self):
        os.umask(0o077)
        runtime = Path("/run/user") / str(os.getuid())
        session = (runtime / "bus").is_socket()
        if session:
            os.environ.update(XDG_RUNTIME_DIR=str(runtime), DBUS_SESSION_BUS_ADDRESS=f"unix:path={runtime}/bus")
        self.rime.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix=".wpl-ice-", dir=self.rime.parent) as tmp:
            work = Path(tmp)
            # Generate the distro's xinputrc separately, without asking im-config
            # to overwrite a manually maintained one.
            self.run("im-config", "-n", "fcitx5", env=dict(os.environ, HOME=tmp, XDG_CONFIG_HOME=tmp))
            rc = (work / ".xinputrc").read_bytes()
            if b"run_im fcitx5" not in rc:
                raise RuntimeError("im-config did not select Fcitx5")
            self.deploy(work)
        self.configure_group(self.keyboards(session))
        xinput = self.home / ".xinputrc"
        # im-config includes a timestamp in the file it generates.
        if not xinput.is_file() or "run_im fcitx5" not in xinput.read_text().splitlines():
            self.put(xinput, rc)
        self.put(self.config / "environment.d/90-fcitx5.conf",
                 "".join(f"{k}={v}\n" for k, v in self.environment.items()).encode())
        desktop = "org.fcitx.Fcitx5.desktop"
        self.put(self.config / "autostart" / desktop,
                 (Path("/usr/share/applications") / desktop).read_bytes())
        # Ubuntu GNOME may leave xdg-desktop-autostart.target inactive.
        self.put(self.config / "systemd/user/gnome-session@ubuntu.target.d/90-fcitx5.conf",
                 f"[Unit]\nWants={self.unit}\n".encode())
        if session:
            ctl = ("systemctl", "--user")
            self.run(*ctl, "daemon-reload")
            if not self.run(*ctl, "is-active", "--quiet", "graphical-session.target", check=False).returncode:
                os.environ.update(self.environment)
                self.run("dbus-update-activation-environment", "--systemd", *self.environment)
                self.run(*ctl, "start", self.unit)
                self.run("fcitx5-remote", "-r", check=False)
