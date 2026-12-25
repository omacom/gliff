"""Install gliff for the current user, run on the remote machine.

gliff sends this script over ssh to `python3 -I -` and reads one JSON line
back. It downloads the gliff package from the Omarchy repository configured in
/etc/pacman.conf, checks it against the repository database and the machine's
own pacman keyring, and copies the binaries to ~/.local. Nothing runs as root
and nothing outside the user's home changes; the download is deleted.

Given a size as its argument it instead puts in place a gliff-server of that
size the client has just uploaded, for a machine whose server is too old.
"""

import contextlib
import fcntl
import hashlib
import json
import os
import pathlib
import platform
import re
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import urllib.request

PACMAN_CONF = pathlib.Path("/etc/pacman.conf")
KEYRING = pathlib.Path("/etc/pacman.d/gnupg")
HOME = pathlib.Path.home()
MANIFEST = HOME / ".local/share/gliff/user-install.json"
LOCK = HOME / ".local/share/gliff/user-install.lock"
# Package path -> where it goes, relative to the home directory, in the order
# they are written. gliff-server goes last: the client offers to install only
# while it is missing, so an install that stops part way is offered again.
FILES = {
    "usr/bin/gliff": ".local/bin/gliff",
    "usr/share/applications/gliff.desktop": ".local/share/applications/gliff.desktop",
    "usr/share/icons/hicolor/scalable/apps/gliff.svg": ".local/share/icons/hicolor/scalable/apps/gliff.svg",
    "usr/bin/gliff-server": ".local/bin/gliff-server",
}
BINARIES = ["usr/bin/gliff", "usr/bin/gliff-server"]
SERVER = FILES["usr/bin/gliff-server"]
# Where the client uploads its own gliff-server for `adopt`.
UPLOAD_DIR = HOME / ".local/bin"
DEFAULT_UPLOAD = ".gliff-server.upload"


@contextlib.contextmanager
def install_lock():
    """Serialize changes to ~/.local/bin/gliff-server and the manifest."""
    LOCK.parent.mkdir(parents=True, exist_ok=True)
    with open(LOCK, "a+") as f:
        fcntl.flock(f.fileno(), fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(f.fileno(), fcntl.LOCK_UN)


def resolve_upload(name):
    if not re.fullmatch(r"\.gliff-server\.upload(?:\.[0-9A-Za-z._-]+)?", name):
        raise Refused("upload", "Unexpected upload path")
    return UPLOAD_DIR / name


class Refused(Exception):
    def __init__(self, code, message):
        super().__init__(message)
        self.code = code


def reply(**fields):
    print(json.dumps(fields), flush=True)


def omarchy_server():
    """The first Server of the [omarchy] section, with $repo and $arch filled in."""
    section = None
    for raw in PACMAN_CONF.read_text().splitlines():
        line = raw.split("#", 1)[0].strip()
        m = re.fullmatch(r"\[(.+)\]", line)
        if m:
            section = m[1]
            continue
        m = re.fullmatch(r"Server\s*=\s*(\S+)", line)
        if section == "omarchy" and m:
            url = m[1].replace("$repo", "omarchy").replace("$arch", platform.machine())
            if not url.startswith("https://"):
                raise Refused("repository", "The Omarchy repository does not use https")
            return url.rstrip("/")
    raise Refused("repository", "No Omarchy package repository is configured in /etc/pacman.conf")


def fetch(url, limit):
    try:
        with urllib.request.urlopen(url, timeout=30) as r:
            data = r.read(limit + 1)
    except OSError as e:
        raise Refused("download", f"Download failed: {e}") from None
    if len(data) > limit:
        raise Refused("download", "Download larger than expected")
    return data


def run(argv, **kw):
    return subprocess.run(argv, capture_output=True, text=True, timeout=60, **kw)


def package_entry(db):
    """FILENAME, VERSION and SHA256SUM of gliff from a repository database."""
    names = run(["bsdtar", "-tf", str(db)])
    if names.returncode:
        raise Refused("repository", "Unreadable repository database")
    entries = [n for n in names.stdout.splitlines() if re.fullmatch(r"gliff-[^-/]+-[^-/]+/desc", n)]
    if len(entries) != 1:
        raise Refused("repository", "gliff is not in the Omarchy repository")
    desc = run(["bsdtar", "-xOf", str(db), entries[0]]).stdout
    fields, key = {}, None
    for line in desc.splitlines():
        if re.fullmatch(r"%[A-Z0-9]+%", line):
            key = line.strip("%")
        elif key and line and key not in fields:
            fields[key] = line
    if fields.get("NAME") != "gliff":
        raise Refused("repository", "Unexpected repository entry")
    name = fields.get("FILENAME", "")
    if not re.fullmatch(r"gliff-[0-9A-Za-z.+_:~-]+\.pkg\.tar\.(zst|xz|gz)", name):
        raise Refused("repository", "Unexpected package file name")
    if not re.fullmatch(r"[0-9a-f]{64}", fields.get("SHA256SUM", "")):
        raise Refused("repository", "The repository lists no checksum for gliff")
    return name, fields.get("VERSION", "?"), fields["SHA256SUM"]


def verify_signature(work, package, signature):
    """Accept only a signature that the machine's own pacman keyring trusts."""
    home = work / "gnupg"
    home.mkdir(mode=0o700)
    copied = False
    for name in ["pubring.gpg", "pubring.kbx", "trustdb.gpg"]:
        if (KEYRING / name).is_file():
            shutil.copyfile(KEYRING / name, home / name)
            copied = True
    if not copied:
        raise Refused("signature", "The pacman keyring is not readable")
    r = run(["gpg", "--homedir", str(home), "--batch", "--no-auto-key-retrieve",
             "--status-fd", "1", "--verify", str(signature), str(package)])
    status = r.stdout.split("\n")
    valid = any(line.startswith("[GNUPG:] VALIDSIG ") for line in status)
    trusted = any(line.startswith(("[GNUPG:] TRUST_FULLY", "[GNUPG:] TRUST_ULTIMATE")) for line in status)
    if r.returncode or not valid or not trusted:
        raise Refused("signature", "The package signature is not trusted by this machine's pacman keyring")


def missing_libraries(paths):
    missing = set()
    for path in paths:
        r = run(["ldd", str(path)])
        missing.update(line.split()[0] for line in r.stdout.splitlines() if "not found" in line)
    return sorted(missing)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def on_path(target):
    """Whether `gliff-server` over ssh here is `target`: ~/.local/bin may be
    missing from PATH, or an older package may come first on it."""
    found = shutil.which("gliff-server")
    return bool(found) and os.path.realpath(found) == os.path.realpath(target)


def read_manifest():
    try:
        manifest = json.loads(MANIFEST.read_text())
    except FileNotFoundError:
        return {}
    except ValueError:
        name = MANIFEST.relative_to(HOME)
        raise Refused("conflict", f"~/{name} is not readable; delete it to install again") from None
    return manifest if isinstance(manifest, dict) else {}


def write_atomic(target, data, mode):
    target.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(prefix=".gliff-", dir=target.parent)
    try:
        with os.fdopen(fd, "wb") as out:
            out.write(data)
        os.chmod(tmp, mode)
        os.replace(tmp, target)
    finally:
        if os.path.exists(tmp):
            os.unlink(tmp)


def write_manifest(manifest):
    write_atomic(MANIFEST, (json.dumps(manifest, indent=2) + "\n").encode(), 0o644)


def mapping(manifest, key):
    value = manifest.get(key)
    return (
        {k: v for k, v in value.items() if isinstance(k, str) and isinstance(v, str) and v}
        if isinstance(value, dict)
        else {}
    )


def owned_hashes(manifest, dest):
    """The contents gliff may have left at `dest`, finished or not."""
    return {
        h
        for h in (mapping(manifest, "files").get(dest), mapping(manifest, "pending").get(dest))
        if h
    }


def verify_owned_file(manifest, dest):
    """Return the digest of an existing gliff-owned file at `dest`, None if
    absent, or raise Refused('conflict', ...) if a foreign file is there."""
    target = HOME / dest
    if not os.path.lexists(target):
        return None
    meta = target.lstat()
    current = (
        digest(target)
        if stat.S_ISREG(meta.st_mode) and meta.st_uid == os.getuid()
        else None
    )
    if current is None or current not in owned_hashes(manifest, dest):
        raise Refused("conflict", f"~/{dest} already exists and was not installed by gliff")
    return current


def unfinished(manifest):
    """An earlier install stopped part way: retry it even though gliff-server may be on PATH."""
    return bool(manifest) and not manifest.get("complete", True)


def desktop_exec(path):
    """`path` as the program of a desktop entry's Exec key."""
    arg = str(path)
    if not re.fullmatch(r"[A-Za-z0-9_/.+,:@=-]+", arg):
        arg = '"' + re.sub(r'(["`$\\])', lambda m: "\\" + m[1], arg) + '"'
    # The key is itself an escaped string, and % starts a field code.
    return arg.replace("\\", "\\\\").replace("%", "%%")


def install(staged, version):
    """Copy staged files into the home directory, replacing only our own.

    The manifest is written before and after every file, so an install that
    stops part way is still recognised as gliff's own and can be retried, and
    gliff-server is written last, so until it is in place the client keeps
    offering that retry."""
    manifest = read_manifest()
    files = mapping(manifest, "files")
    pending = mapping(manifest, "pending")
    for dest in FILES.values():
        current = verify_owned_file(manifest, dest)
        if current is not None:
            files[dest] = current
        else:
            pending.pop(dest, None)
    for dest in list(pending):
        if dest not in FILES.values():
            target = HOME / dest
            if os.path.lexists(target):
                meta = target.lstat()
                if (
                    stat.S_ISREG(meta.st_mode)
                    and meta.st_uid == os.getuid()
                    and digest(target) == pending[dest]
                ):
                    files[dest] = pending[dest]
            del pending[dest]
    manifest = {"version": version, "complete": False, "files": files, "pending": pending}
    for source, dest in FILES.items():
        data = (staged / source).read_bytes()
        if source.endswith(".desktop"):
            # Launchers do not always see ~/.local/bin on PATH.
            exec_line = "Exec=" + desktop_exec(HOME / ".local/bin/gliff")
            data = re.sub(r"^Exec=gliff\b", lambda _: exec_line, data.decode(), flags=re.M).encode()
        manifest["pending"][dest] = hashlib.sha256(data).hexdigest()
        try:
            write_manifest(manifest)
            write_atomic(HOME / dest, data, 0o755 if source in BINARIES else 0o644)
        except OSError as e:
            raise Refused("write", f"Cannot write ~/{dest}: {e.strerror or e}") from None
        manifest["files"][dest] = manifest["pending"].pop(dest)
        write_manifest(manifest)
    manifest["complete"] = True
    manifest.pop("pending", None)
    write_manifest(manifest)


def check_upload(upload, size):
    """The version and verified bytes of the uploaded gliff-server."""
    if upload.stat().st_size != size:
        raise Refused("upload", "The upload did not finish")
    data = upload.read_bytes()
    if len(data) != size:
        raise Refused("upload", "The upload did not finish")
    os.chmod(upload, 0o755)
    try:
        help_text = run([str(upload), "--help"])
        version = run([str(upload), "--version"]).stdout.split()
    except OSError as e:
        raise Refused("incompatible", f"This gliff-server does not run on that machine: {e.strerror}") from None
    if help_text.returncode or "--control" not in help_text.stdout:
        why = help_text.stderr.strip().splitlines()[-1:] or ["it failed to start"]
        raise Refused("incompatible", f"This gliff-server does not run on that machine: {why[0]}")
    return (version[-1] if version else "?"), data


def adopt(size, upload_name=DEFAULT_UPLOAD):
    """Replace ~/.local/bin/gliff-server with the one just uploaded.

    Like `install` it replaces only gliff's own file, and the upload has to
    run here first, so a failure leaves the working server in place."""
    upload = resolve_upload(upload_name)
    try:
        version, data = check_upload(upload, size)
        with install_lock():
            manifest = read_manifest()
            files = mapping(manifest, "files")
            pending = mapping(manifest, "pending")
            current = verify_owned_file(manifest, SERVER)
            if current is not None:
                files[SERVER] = current
            else:
                pending.pop(SERVER, None)
            target = HOME / SERVER
            pending[SERVER] = hashlib.sha256(data).hexdigest()
            write_manifest({"version": version, "complete": False, "files": files, "pending": pending})
            write_atomic(target, data, 0o755)
            files[SERVER] = pending.pop(SERVER)
            complete = not pending and (
                manifest.get("complete", True)
                or set(files) == {SERVER}
                or all(d in files for d in FILES.values())
            )
            done = {"version": version, "complete": complete, "files": files}
            if pending:
                done["pending"] = pending
            write_manifest(done)
    finally:
        upload.unlink(missing_ok=True)
    reply(ok=True, status="installed", version=version, path=str(target), on_path=on_path(target))


def _interrupted(_signum, _frame):
    raise Refused("upload", "The upload was interrupted")


def main():
    if len(sys.argv) > 1:
        signal.signal(signal.SIGHUP, _interrupted)
        signal.signal(signal.SIGTERM, _interrupted)
        upload_name = sys.argv[2] if len(sys.argv) > 2 else DEFAULT_UPLOAD
        return adopt(int(sys.argv[1]), upload_name)
    found = shutil.which("gliff-server")
    if found and not unfinished(read_manifest()):
        return reply(ok=True, status="present", path=found)
    if not (shutil.which("Hyprland") or shutil.which("hyprctl")):
        raise Refused("hyprland", "gliff needs Hyprland on that machine")
    for tool in ["bsdtar", "gpg", "ldd"]:
        if not shutil.which(tool):
            raise Refused("dependency", f"{tool} is missing on that machine")
    base = omarchy_server()
    with tempfile.TemporaryDirectory(prefix="gliff-install-") as d:
        work = pathlib.Path(d)
        db = work / "omarchy.db"
        db.write_bytes(fetch(f"{base}/omarchy.db", 64 << 20))
        name, version, sha256 = package_entry(db)
        package, signature = work / name, work / (name + ".sig")
        package.write_bytes(fetch(f"{base}/{name}", 256 << 20))
        if digest(package) != sha256:
            raise Refused("checksum", "The package does not match the repository checksum")
        signature.write_bytes(fetch(f"{base}/{name}.sig", 64 << 10))
        verify_signature(work, package, signature)
        staged = work / "root"
        staged.mkdir()
        r = run(["bsdtar", "-xf", str(package), "-C", str(staged), *FILES])
        if r.returncode or not all((staged / f).is_file() for f in FILES):
            raise Refused("package", "The package does not contain the expected files")
        missing = missing_libraries(staged / b for b in BINARIES)
        if missing:
            raise Refused("libraries", "Missing libraries on that machine: " + ", ".join(missing))
        with install_lock():
            install(staged, version)
    reply(ok=True, status="installed", version=version, path=str(HOME / SERVER), on_path=on_path(HOME / SERVER))


if __name__ == "__main__":
    try:
        main()
    except Refused as e:
        reply(ok=False, code=e.code, message=str(e))
    except Exception as e:  # Report, never a traceback the client cannot read.
        reply(ok=False, code="error", message=f"{type(e).__name__}: {e}"[:300])
