# Runs on the server under its python3, read from stdin. It must parse on any Python 3,
# or an old one could not say that it is old
import os
import struct
import sys

sys.stdout.buffer.write(b"unidb-ready\n")

try:
    import json
    import select
    import sqlite3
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
MAX_VALUE = 8 * 1024 * 1024
MAX_SCHEMA = 4 * 1024 * 1024
MAX_TABLES = 10000
MAX_SCANNED = 20000
MAX_FILES = 1000
CHUNK = 256 * 1024

ATTACH, PRAGMA, LAST_ACTION = 24, 19, 33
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


def tell_failure(error, schema=None):
    message = str(error) or type(error).__name__
    code = getattr(error, "sqlite_errorcode", None)
    if code is None and isinstance(error, sqlite3.DatabaseError):
        code = next((code for start, code in CODES if message.startswith(start)), 1)
    code = None if code is None else str(code)
    tell({"failed": {"message": message[:4000], "code": code, "schema": schema}})


def home(path):
    return os.path.expanduser(path) if path.startswith("~/") else path


def connect(path, mode):
    address = "file://" + quote(home(path).encode("utf-8", "surrogateescape")) + "?mode=" + mode
    db = sqlite3.connect(address, uri=True, isolation_level=None, check_same_thread=False)
    db.execute("select count(*) from sqlite_master").fetchone()
    return db


class Server:
    def __init__(self):
        self.db = None
        self.jobs = Queue()
        self.lock = threading.Lock()
        self.run_id = None
        self.is_leaving = False
        self.writes = False
        self.reads_only = True
        self.schema_version = None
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
        os._exit(1)

    def serve(self, path, may_write):
        self.reads_only = not may_write
        self.db = connect(path, "rw" if may_write else "ro")
        self.db.text_factory = Text
        self.db.set_authorizer(self.authorizer)
        tell("opened")
        while not self.is_leaving:
            job = self.jobs.get()
            if job is None:
                break
            if "ping" in job:
                tell("pong")
            else:
                self.run(job)
        self.db.close()

    def authorize(self, action, first, second, *_):
        if action in WRITES:
            self.writes = True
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

    # Tables and views, when they are others than last time. Python tells neither the declared
    # types nor the place of an error, and the program finds both with them
    def new_schema(self):
        version = self.db.execute("pragma schema_version").fetchone()[0]
        if version == self.schema_version:
            return None
        found = self.db.execute(
            "select sql from sqlite_master where type in ('table', 'view') and sql is not null"
        )
        tables, size = [], 0
        for (sql,) in islice(found, MAX_TABLES):
            size += len(sql)
            if size > MAX_SCHEMA:
                tables = []
                break
            tables.append(sql.decode("utf-8", "replace"))
        found.close()
        self.schema_version = version
        return tables

    def run(self, job):
        # Set again, or a statement that Python has kept would not be asked about
        self.db.set_authorizer(self.authorizer)
        self.writes = False
        with self.lock:
            self.run_id = job["run"]
        cursor = self.db.cursor()
        affected = failure = schema = None
        try:
            cursor.execute(job["sql"])
            writes = self.writes
            if cursor.description:
                names = [column[0] for column in cursor.description]
                columns = {"names": names, "writes": writes, "schema": self.new_schema()}
                tell({"columns": columns})
                self.send_rows(cursor, job["cell"], job["room"])
            elif writes:
                affected = self.db.execute("select changes()").fetchone()[0]
        except OSError:
            raise
        except Exception as error:
            failure = error
        cursor.close()
        if failure:
            try:
                schema = self.new_schema()
            except sqlite3.Error:
                pass
        with self.lock:
            self.run_id = None
        if failure:
            tell_failure(failure, schema)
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
