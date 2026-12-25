#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""ext2/3/4 against Linux itself. Runs on Linux, as root.

  ext-linux.py make <dir>            volumes made and filled by the kernel:
                                     <dir>/img/*.img and <dir>/*.content.json
  ext-linux.py verify <img> <json>   a volume written by Coffer: e2fsck, the
                                     kernel must see exactly the files of the
                                     manifest, an ordinary user must be able
                                     to change them; then Linux changes the
                                     volume and writes <img>.linux.json, for
                                     Coffer to read back
"""
import hashlib
import json
import os
import random
import subprocess
import sys
import tempfile


def run(*a, ok=(0,)):
    p = subprocess.run(a, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    if p.returncode not in ok:
        sys.exit(f"{' '.join(a)}: exit {p.returncode}\n{p.stdout[-3000:]}")
    return p.stdout


class Mount:
    def __init__(self, img, opts="loop"):
        self.img, self.opts = img, opts

    def __enter__(self):
        self.dir = tempfile.mkdtemp()
        run("mount", "-o", self.opts, self.img, self.dir)
        return self.dir

    def __exit__(self, *_):
        run("umount", self.dir)
        os.rmdir(self.dir)


def manifest(top):
    out = []
    for d, dirs, files in os.walk(top):
        for n in sorted(dirs + files):
            p = os.path.join(d, n)
            rel = "/" + os.path.relpath(p, top)
            if rel == "/lost+found" and not os.listdir(p):
                continue
            st = os.lstat(p)
            e = {"path": rel, "dir": False, "size": 0, "sha256": "unsupported", "mtime": int(st.st_mtime)}
            if os.path.isdir(p) and not os.path.islink(p):
                e.update(dir=True, sha256="")
            elif os.path.isfile(p) and not os.path.islink(p):
                h = hashlib.sha256()
                with open(p, "rb") as f:
                    while b := f.read(1 << 20):
                        h.update(b)
                e.update(size=st.st_size, sha256=h.hexdigest())
            out.append(e)
    return sorted(out, key=lambda e: e["path"])


def save(path, m):
    with open(path, "w", encoding="utf-8") as f:
        json.dump(m, f, ensure_ascii=False, indent=0)


def fsck(img):
    run("e2fsck", "-fn", img)


VOLUMES = {
    "ext2-1k": (24, "ext2", "-b 1024"),
    "ext2-4k": (48, "ext2", "-b 4096"),
    "ext3-1k": (40, "ext3", "-b 1024"),
    "ext3-4k": (64, "ext3", "-b 4096"),
    "ext4-default": (600, "ext4", ""),
    "ext4-small": (40, "ext4", ""),
    "ext4-1k": (48, "ext4", "-b 1024"),
    "ext4-2k": (64, "ext4", "-b 2048"),
    "ext4-nojournal": (64, "ext4", "-O ^has_journal"),
    "ext4-nocsum": (64, "ext4", "-O ^metadata_csum,uninit_bg"),
    "ext4-32bit": (64, "ext4", "-O ^64bit"),
    "ext4-metabg": (300, "ext4", "-b 1024 -O meta_bg,^resize_inode"),
    "ext4-inline": (64, "ext4", "-O inline_data"),
    "ext4-bigalloc": (128, "ext4", "-O bigalloc -C 16384"),
    "ext4-quota": (64, "ext4", "-O quota"),
}


def fill(top, r):
    def put(name, data):
        with open(os.path.join(top, name), "wb") as f:
            f.write(data)

    for n in (0, 1, 59, 60, 61, 100, 150, 160, 1023, 1024, 1025, 4095, 4096, 4097, 70000, 3000000):
        put(f"size-{n}.bin", r.randbytes(n))
    put("àèìòù €漢字😀.txt", "ciao\n".encode())
    put("dots: ? * and | bar.txt", b"allowed on Linux")
    put("n" * 255, b"longest name")
    os.mkdir(f"{top}/empty")
    # An index of one level, and of two where blocks are small.
    for d, n in (("many", 3000), ("more", 9000 if os.statvfs(top).f_files > 20000 else 500)):
        os.mkdir(f"{top}/{d}")
        for i in range(n):
            with open(f"{top}/{d}/file with a long enough name {i:05}", "wb") as f:
                if i % 10 == 0:
                    f.write(b"%d" % i)
    for i in range(0, 3000, 3):
        os.remove(f"{top}/many/file with a long enough name {i:05}")
    # Holes, space reserved and never written, partly written.
    with open(f"{top}/sparse.bin", "wb") as f:
        for i in (0, 5, 77, 900, 5000):
            f.seek(i * 10007)
            f.write(b"x%d" % i)
        f.truncate(60_000_000)
    with open(f"{top}/reserved.bin", "wb") as f:
        try:
            os.posix_fallocate(f.fileno(), 0, 1_000_000)
        except OSError:
            pass
        for i in range(0, 40, 3):
            os.pwrite(f.fileno(), b"written", i * 20000 + 5)
    # Fragments: two files that grow together, synced each time.
    with open(f"{top}/frag-a.bin", "wb", 0) as a, open(f"{top}/frag-b.bin", "wb", 0) as b:
        for i in range(500):
            for f in (a, b):
                f.write(r.randbytes(4096))
                os.fdatasync(f.fileno())
    os.remove(f"{top}/frag-b.bin")
    os.link(f"{top}/size-100.bin", f"{top}/second name.bin")
    os.symlink("size-100.bin", f"{top}/short link")
    os.symlink("x" * 200, f"{top}/long link")
    os.mkfifo(f"{top}/channel")
    os.mknod(f"{top}/device", 0o600 | 0o020000, os.makedev(1, 3))
    try:
        os.setxattr(f"{top}/size-4096.bin", "user.note", b"v" * 100)
        for n in (4095, 4097):
            os.setxattr(f"{top}/size-{n}.bin", "user.big", b"v" * 700)
    except OSError:
        pass
    os.makedirs(f"{top}/a/b/c/d/e")
    put("a/b/c/d/e/deep.txt", b"deep")
    os.utime(f"{top}/a/b/c/d/e/deep.txt", (5_000_000_000, 5_000_000_000))
    os.utime(f"{top}/size-1.bin", (-1000, -1000))


def make(out):
    os.makedirs(f"{out}/img", exist_ok=True)
    for name, (mib, kind, opts) in VOLUMES.items():
        img = f"{out}/img/{name}.img"
        if os.path.exists(img):
            os.remove(img)
        run("truncate", "-s", f"{mib}M", img)
        run("mke2fs", "-q", "-F", "-t", kind, *opts.split(), img)
        with Mount(img) as top:
            fill(top, random.Random(name))
        fsck(img)
        with Mount(img, "loop,ro") as top:
            save(f"{out}/{name}.content.json", manifest(top))
        print("made", name)
    # Copied while in use: the journal has changes not in place yet.
    img, dirty = f"{out}/img/ext4-small.img", f"{out}/img/ext4-unclean.img"
    work = f"{out}/work.img"
    run("cp", img, work)
    with Mount(work, "loop") as top:
        for i in range(200):
            with open(f"{top}/new {i}", "wb") as f:
                f.write(b"n" * 5000)
        fd = os.open(top, os.O_RDONLY)
        os.fsync(fd)
        os.close(fd)
        run("cp", work, dirty)
    os.remove(work)
    print("made ext4-unclean")


def verify(img, want_path):
    fsck(img)
    keys = ("path", "dir", "size", "sha256")
    with open(want_path, encoding="utf-8-sig") as f:
        want = {e["path"]: e for e in json.load(f)}
    with open(img, "rb") as f:
        f.seek(1024 + 0x18)
        if 1024 << f.read(1)[0] > 32768:
            print(f"OK {os.path.basename(img)}: e2fsck only, too large blocks for this kernel")
            return
    before = subprocess.run(["dmesg"], stdout=subprocess.PIPE, text=True).stdout
    with Mount(img) as top:
        got = {e["path"]: e for e in manifest(top)}
        if set(got) != set(want):
            sys.exit(f"{img}: other files: {sorted(set(got) ^ set(want))[:10]}")
        for p, e in want.items():
            if any(e[k] != got[p][k] for k in keys if e["sha256"] != "unsupported"):
                sys.exit(f"{img}: {p} is different: {e} {got[p]}")

        # In volumes made by Coffer: the first user, not the administrator.
        owner = os.stat(top).st_uid
        def as_user(cmd):
            run("setpriv", f"--reuid={owner}", f"--regid={owner}", "--clear-groups", "sh", "-ec", cmd)

        os.chmod(os.path.dirname(top), 0o1777)
        os.chmod(top, os.stat(top).st_mode)
        fs = os.statvfs(top)
        room = fs.f_bavail * fs.f_bsize > 4 << 20 and fs.f_favail > 1000
        if room:
            files = [p for p, e in got.items() if not e["dir"] and e["sha256"] != "unsupported"][:5]
            for p in files:
                as_user(f"printf more >> '{top}{p}'")
            as_user(f"cd '{top}'; mkdir -p linux/x; for i in $(seq 400); do echo $i > \"linux/file of linux $i\"; done")
            as_user(f"cd '{top}'; if [ -d coffer/many ]; then for i in $(seq 300); do echo $i > \"coffer/many/added by linux $i\"; done; rm coffer/many/f1*.txt; mv coffer/many/f2*.txt linux/x/; fi")
        after = subprocess.run(["dmesg"], stdout=subprocess.PIPE, text=True).stdout
        bad = [l for l in after[len(before):].splitlines() if "EXT4-fs" in l and ("error" in l or "warning" in l)]
        if bad:
            sys.exit(f"{img}: the kernel says {bad[:5]}")
    fsck(img)
    with Mount(img, "loop,ro") as top:
        save(f"{img}.linux.json", manifest(top))
    print(f"OK {os.path.basename(img)}: {len(want)} entries" + ("" if room else ", full: not changed by Linux"))


if len(sys.argv) == 3 and sys.argv[1] == "make":
    make(sys.argv[2])
elif len(sys.argv) == 4 and sys.argv[1] == "verify":
    verify(*sys.argv[2:])
else:
    sys.exit(__doc__)
