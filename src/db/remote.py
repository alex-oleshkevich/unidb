# Runs on the server under its python3, read from stdin. It must parse on any Python 3,
# or an old one could not say that it is old
import os
import struct
import sys

sys.stdout.buffer.write(b"unidb-ready\n")

try:
    import json
    import pwd
    import re
    import select
    import sqlite3
    import stat
    import tempfile
    import threading
    from itertools import islice
    from queue import Queue
    from time import monotonic, sleep
    from urllib.parse import quote
except ImportError as error:
    missing = str(error)
else:
    missing = None

PYTHON = (3, 6)
SQLITE = (3, 26)
# The program sends an empty line every 30 seconds
SILENCE = 120
FLUSH_AFTER = 0.05
CLOSING = 8
MAX_VALUE = 8 * 1024 * 1024
MAX_TABLES = 100
MAX_COLUMNS = 10000
MAX_SCANNED = 20000
MAX_FILES = 1000
CHUNK = 256 * 1024

ATTACH, PRAGMA, READ, LAST_ACTION = 24, 19, 20, 33
WRITES = set(range(1, 19)) | {23, 26, 27, 28, 29, 30}
READING_PRAGMAS = {
    "table_info",
    "table_xinfo",
    "table_list",
    "index_list",
    "index_info",
    "index_xinfo",
    "foreign_key_list",
    "foreign_key_check",
    "integrity_check",
    "quick_check",
}
# Python before 3.11 does not tell the code
CODES = [
    ("database is locked", 5),
    ("database table is locked", 6),
    ("attempt to write a readonly", 8),
    ("interrupted", 9),
    ("database disk image is malformed", 11),
    ("unable to open", 14),
    ("not authorized", 23),
    ("access to ", 23),
    ("file is not a database", 26),
]


class Text(bytes):
    pass


out = sys.stdout.buffer


def tell(message):
    body = json.dumps(message, ensure_ascii=False).encode("utf-8", "replace")
    out.write(b"J" + struct.pack(">I", len(body)) + body)
    out.flush()


class Refused(Exception):
    pass


def tell_failure(error, tables=None):
    message = str(error) or type(error).__name__
    code = "owner" if isinstance(error, Refused) else getattr(error, "sqlite_errorcode", None)
    if code is None and isinstance(error, sqlite3.DatabaseError):
        code = next((code for start, code in CODES if message.startswith(start)), 1)
    code = None if code is None else str(code)
    tell({"failed": {"message": message[:4000], "code": code, "tables": tables or []}})


def home(path):
    return os.path.expanduser(path) if path.startswith("~/") else path


# Opening a WAL database makes the files beside it when they are not there, and then they are ours.
# Whoever uses the database has to be able to use them too
def refuse_to_lock_out(path):
    path = os.path.realpath(home(path).encode("utf-8", "surrogateescape"))
    try:
        with open(path, "rb") as file:
            is_wal = file.read(20)[18:] == b"\2\2"
            database = os.fstat(file.fileno())
        folder = os.stat(os.path.dirname(path))
    except OSError:
        return
    is_beside = all(os.path.exists(path + end) for end in (b"-wal", b"-shm"))
    # SQLite gives the files of root to the owner itself, and all have the mode of the database
    if not is_wal or is_beside or os.geteuid() == 0 or database.st_mode & stat.S_IWOTH:
        return
    is_of_folder = folder.st_mode & stat.S_ISGID or not sys.platform.startswith("linux")
    group = folder.st_gid if is_of_folder else os.getegid()
    is_same_group = group == database.st_gid
    is_owner_in = database.st_uid == os.geteuid() or (
        database.st_mode & stat.S_IWGRP and is_in_group(database.st_uid, database.st_gid)
    )
    # Who only reads the database reads those files too
    only_group = (database.st_mode >> 3) & ~database.st_mode & 0o6
    if not is_owner_in or (only_group and not is_same_group):
        raise Refused("Opening this file here would lock out another user of it")


def is_in_group(user, group):
    try:
        person = pwd.getpwuid(user)
    except KeyError:
        return False
    return group in os.getgrouplist(person.pw_name, person.pw_gid)


def connect(path, mode):
    refuse_to_lock_out(path)
    address = "file://" + quote(home(path).encode("utf-8", "surrogateescape")) + "?mode=" + mode
    db = sqlite3.connect(address, uri=True, isolation_level=None, check_same_thread=False)
    db.execute("select count(*) from sqlite_master").fetchone()
    return db


class Server:
    def __init__(self):
        self.db = self.cursor = None
        self.jobs = Queue()
        self.lock = threading.Lock()
        self.run_id = None
        self.is_leaving = False
        self.writes = False
        self.reads_only = True
        self.has_read = False
        # One object for good: Python before 3.11 frees a second one that is equal, and crashes
        self.authorizer = self.authorize

    def listen(self):
        rest = b""
        try:
            while select.select([sys.stdin.buffer], [], [], SILENCE)[0]:
                chunk = sys.stdin.buffer.read1(65536)
                if not chunk:
                    break
                lines = (rest + chunk).split(b"\n")
                rest = lines.pop()
                for line in filter(None, lines):
                    self.hear(json.loads(line.decode()))
        finally:
            self.leave()

    def hear(self, message):
        if "cancel" not in message:
            self.jobs.put(message)
            return
        # Never the statement after the one that was meant
        with self.lock:
            if self.db and self.run_id == message["cancel"]:
                self.db.interrupt()

    # Nobody is there any more: what runs is rolled back, and nothing holds the file
    def leave(self):
        self.is_leaving = True
        self.jobs.put(None)
        for _ in range(20):
            if self.db:
                try:
                    self.db.interrupt()
                except sqlite3.Error:
                    pass
            sleep(0.1)
        # The answer is stuck on its way, and so is the thread that would close. A long function of
        # SQL cannot be interrupted, and closing would wait for it
        closing = threading.Thread(target=self.close, daemon=True)
        closing.start()
        closing.join(CLOSING)
        os._exit(1)

    # Without it an open transaction leaves its journal, and nobody can read before a writer comes
    def close(self):
        # An open cursor would keep the transaction of a closed connection
        for part, end in ((self.cursor, "close"), (self.db, "rollback"), (self.db, "close")):
            try:
                getattr(part, end)()
            except (AttributeError, sqlite3.Error):
                pass

    def serve(self, path, may_write):
        self.reads_only = not may_write
        self.db = connect(path, "rw" if may_write else "ro")
        self.db.text_factory = Text
        self.db.set_authorizer(self.authorizer)
        try:
            tell("opened")
            while not self.is_leaving:
                job = self.jobs.get()
                if job is None:
                    break
                if "ping" in job:
                    tell("pong")
                else:
                    self.run(job)
        finally:
            self.close()

    def authorize(self, action, first, second, *_):
        if action in WRITES:
            self.writes = True
        if action == READ:
            self.has_read = True
        if not self.reads_only:
            return sqlite3.SQLITE_OK
        is_setting = action == PRAGMA and second is not None
        if (
            action == ATTACH
            or not 0 < action <= LAST_ACTION
            or (is_setting and first.lower() not in READING_PRAGMAS)
        ):
            return sqlite3.SQLITE_DENY
        return sqlite3.SQLITE_OK

    # The columns of the tables and views that the statement may name. Python tells neither the
    # declared types nor the place of an error, and the program finds both with them
    def tables_in(self, sql):
        words = set(re.findall(r"\w+", sql.lower()))
        tables, count = [], 0
        for place in ("temp", "main"):
            master = "sqlite_temp_master" if place == "temp" else "sqlite_master"
            names = self.db.execute(
                "select name from %s where type in ('table', 'view')" % master
            ).fetchall()
            for name in (name.decode("utf-8", "replace") for (name,) in names):
                if not words.issuperset(re.findall(r"\w+", name.lower())):
                    continue
                try:
                    found = self.db.execute(
                        "select name, type from pragma_table_xinfo(?, ?) where hidden <> 1",
                        (name, place),
                    ).fetchall()
                except sqlite3.Error:
                    continue
                count += len(found)
                if len(tables) == MAX_TABLES or count > MAX_COLUMNS:
                    return tables
                columns = [[(part or b"").decode("utf-8", "replace") for part in row] for row in found]
                tables.append([place == "temp", name, columns])
        return tables

    # What only helps to show a result must not spoil it
    def try_tables_in(self, sql):
        try:
            return self.tables_in(sql)
        except sqlite3.Error:
            return []

    def run(self, job):
        # Set again, or a statement that Python has kept would not be asked about
        self.db.set_authorizer(self.authorizer)
        self.writes = self.has_read = False
        with self.lock:
            self.run_id = job["run"]
        cursor = self.cursor = self.db.cursor()
        affected = failure = None
        try:
            cursor.execute(job["sql"])
            writes = self.writes
            if cursor.description:
                names = [column[0] for column in cursor.description]
                # One that reads nothing may wait here for the lock of another program
                tables = self.try_tables_in(job["sql"]) if self.has_read else []
                columns = {"names": names, "writes": writes, "tables": tables}
                tell({"columns": columns})
                self.send_rows(cursor, job["cell"], job["room"])
            elif writes:
                # It is saved by now, and a late cancel must not tell otherwise
                with self.lock:
                    self.run_id = None
                affected = self.db.execute("select changes()").fetchone()[0]
        except OSError:
            raise
        except Exception as error:
            failure = error
        cursor.close()
        tables = []
        if type(failure) is sqlite3.OperationalError and "locked" not in str(failure):
            tables = self.try_tables_in(job["sql"])
        with self.lock:
            self.run_id = None
        if failure:
            tell_failure(failure, tables)
        else:
            tell({"end": {"affected": affected}})

    def send_rows(self, cursor, max_cell, room):
        flushed = monotonic()
        for row in cursor:
            parts = [b"R"]
            for value in row:
                if value is None:
                    parts.append(b"n")
                elif isinstance(value, int):
                    parts.append(struct.pack(">cq", b"i", value))
                elif isinstance(value, float):
                    parts.append(struct.pack(">cd", b"f", value))
                else:
                    keep = size = len(value)
                    if size > max_cell:
                        keep = min(size, MAX_VALUE)
                        if keep > room:
                            keep = max_cell
                        else:
                            room -= keep
                    is_text = isinstance(value, Text)
                    if is_text and keep < size:
                        try:
                            value.decode("utf-8")
                        except UnicodeDecodeError:
                            is_text = False
                    parts.append(struct.pack(">cQI", b"t" if is_text else b"b", size, keep))
                    parts.append(value[:keep])
            out.write(b"".join(parts))
            now = monotonic()
            if now - flushed >= FLUSH_AFTER:
                out.flush()
                flushed = now

    def copy(self, path):
        source = connect(path, "ro")
        folder = "/var/tmp" if os.access("/var/tmp", os.W_OK | os.X_OK) else None
        file, name = tempfile.mkstemp(prefix="unidb-", dir=folder)
        # The name goes before anything is in the file, so nothing is left however this ends
        try:
            target = sqlite3.connect(name, isolation_level=None)
            target.execute("pragma journal_mode = off").fetchall()
            target.execute("pragma synchronous = off")
        finally:
            os.unlink(name)
        try:
            source.backup(target)
        except sqlite3.Error as error:
            place = os.path.dirname(name)
            raise sqlite3.OperationalError("cannot copy through %s: %s" % (place, error))
        target.close()
        source.close()
        tell({"size": os.fstat(file).st_size})
        os.lseek(file, 0, os.SEEK_SET)
        while True:
            chunk = os.read(file, CHUNK)
            if not chunk:
                break
            out.write(b"C" + struct.pack(">I", len(chunk)) + chunk)
        tell({"end": {"affected": None}})


def list_files(path):
    folder = home(path)
    found, seen = [], 0
    with os.scandir(folder.encode("utf-8", "surrogateescape")) as entries:
        for entry in islice(entries, MAX_SCANNED):
            seen += 1
            try:
                found.append([not entry.is_dir(), entry.name.decode("utf-8")])
            except (OSError, UnicodeDecodeError):
                pass
    found.sort()
    is_cut = seen == MAX_SCANNED or len(found) > MAX_FILES
    tell({"files": {"dir": folder, "found": found[:MAX_FILES], "is_cut": is_cut}})


def main():
    def lacks(what):
        body = '{"failed": {"message": "%s", "code": "python3"}}' % what.replace('"', "'")
        body = body.encode("ascii", "replace")
        out.write(b"J" + struct.pack(">I", len(body)) + body)
        out.flush()

    if sys.version_info < PYTHON:
        return lacks("python3 there is %d.%d, and unidb needs 3.6" % sys.version_info[:2])
    if missing:
        return lacks("python3 there is not complete: " + missing)
    if sqlite3.sqlite_version_info < SQLITE:
        return lacks("SQLite there is %s, and unidb needs 3.26" % sqlite3.sqlite_version)

    request = json.loads(sys.stdin.buffer.readline().decode())
    server = Server()
    threading.Thread(target=server.listen, daemon=True).start()
    try:
        if "list" in request:
            list_files(request["list"])
        elif "copy" not in request:
            server.serve(request["open"], request["may_write"])
        elif hasattr(sqlite3.Connection, "backup"):
            server.copy(request["copy"])
        else:
            lacks("python3 there is %d.%d, and a copy needs 3.7" % sys.version_info[:2])
    except BrokenPipeError:
        pass
    except Exception as error:
        tell_failure(error)


try:
    main()
finally:
    # A thread that waits for input would hold the end up
    os._exit(0)
