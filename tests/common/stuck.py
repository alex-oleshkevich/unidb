# Starts the program for a server and never reads what a query sends, then ends its input
import json
import subprocess
import sys

program, path = open(sys.argv[1], "rb").read(), sys.argv[2]
command = "import sys;exec(sys.stdin.buffer.read(%d))" % len(program)
helper = subprocess.Popen(
    [sys.executable, "-I", "-B", "-c", command], stdin=subprocess.PIPE, stdout=subprocess.PIPE
)


def send(request):
    helper.stdin.write(json.dumps(request).encode() + b"\n")
    helper.stdin.flush()


helper.stdin.write(program)
send({"open": path, "may_write": True})
seen = b""
while b'"opened"' not in seen:
    seen += helper.stdout.read(1)
endless = "with recursive n(i) as (select 1 union all select i + 1 from n) select i from n"
for run, sql in enumerate(["pragma cache_size = 10", "begin", "update t set a = 1", endless]):
    send({"run": run, "sql": sql, "cell": 10, "room": 10})
while b'"columns"' not in seen:
    seen += helper.stdout.read(1)
helper.stdin.close()
helper.wait()
