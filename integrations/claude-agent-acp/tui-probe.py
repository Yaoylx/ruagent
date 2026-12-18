"""Drive the actual terminal UI against the Claude Code worker (TESTING.md).

Uses the fixture made by `probe.mjs --scenario setup` and the real ~/.claude
configuration, so it sends model requests. R2: permission request answered
with a wrong option, the right option, and a dismissal. R3: cancel while a
foreground command runs.
"""
import argparse, fcntl, json, os, pathlib, pty, re, select, signal, struct, subprocess, termios, time

parser = argparse.ArgumentParser()
parser.add_argument('--fixture', required=True)
parser.add_argument('--binary', required=True)
args = parser.parse_args()
root = pathlib.Path(args.fixture).resolve()
project = root / 'project'
home = root / 'ruagent'
env = {k: v for k, v in os.environ.items()
       if not (k.startswith('PI_') or k.startswith('RUAGENT_') or k in ('NODE_OPTIONS', 'CLAUDE_CODE_EXECUTABLE'))}
env.update(RUAGENT_HOME=str(home), TERM='xterm-256color')
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 45, 200, 0, 0))
proc = subprocess.Popen([str(pathlib.Path(args.binary).resolve()), 'new'], cwd=project, env=env,
                        stdin=slave, stdout=slave, stderr=slave, start_new_session=True)
os.close(slave)
transcript = bytearray()


def pump():
    ready, _, _ = select.select([master], [], [], .05)
    if ready:
        try:
            chunk = os.read(master, 65536)
            transcript.extend(chunk)
            if b'\x1b[6n' in chunk:
                os.write(master, b'\x1b[1;1R')
        except OSError:
            pass


def wait(check, timeout=300):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        pump()
        if check():
            return
        if proc.poll() is not None:
            raise AssertionError('UI exited early')
    raise AssertionError('Timed out waiting for terminal action')


def send(command):
    os.write(master, b'\x1b[200~' + command.encode() + b'\x1b[201~\r')


def screen_text(start=0):
    plain = re.sub(r'\x1b\[[0-?]*[ -/]*[@-~]', '', transcript[start:].decode(errors='replace'))
    return re.sub(r'\s+', '', plain)


def record(task_id):
    found = list(home.glob(f'projects/*/tasks/{task_id}.json'))
    return json.loads(found[0].read_text()) if found else None


def permission_requests(task_id):
    found = list(home.glob(f'projects/*/tasks/{task_id}.claude.events.jsonl'))
    if not found:
        return []
    requests = []
    for line in found[0].read_text().splitlines():
        message = json.loads(line)['message']
        if message.get('method') == 'session/request_permission':
            requests.append(message['params'])
    return requests


def processes():
    out = subprocess.run(['ps', '-axo', 'pid=,command='], capture_output=True, text=True, check=True).stdout
    return [(int(row.split(None, 1)[0]), row.split(None, 1)[1]) for row in out.splitlines() if row.strip()]


result = {}
try:
    wait(lambda: b'\x1b[?1049h' in transcript, 30)
    for _ in range(10):
        pump()
    # R2: permission requests in default mode.
    send('/worker run claude-ask r2 Use the Write tool to create x.txt containing x. After that, use the Write tool to create y.txt containing y. Then reply DONE.')
    wait(lambda: len(permission_requests('r2')) >= 1)
    first = permission_requests('r2')[0]
    allow = next(o['optionId'] for o in first['options'] if o['kind'] == 'allow_once')
    send('/worker select q1 not-an-option')
    # The worker rejects the answer and keeps the request open: nothing is
    # written and the task keeps running.
    end = time.monotonic() + 5
    while time.monotonic() < end:
        pump()
    assert not (project / 'x.txt').exists()
    assert record('r2')['status'] == 'running'
    send(f'/worker select q1 {allow}')
    wait(lambda: (project / 'x.txt').exists())
    wait(lambda: len(permission_requests('r2')) >= 2)
    send('/worker dismiss q2')
    wait(lambda: (r := record('r2')) is not None and r['status'] not in ('running', 'pending'))
    r2 = record('r2')
    result['r2'] = {
        'status': r2['status'], 'termination': r2['claude']['outcome']['termination'],
        'stop_reason': r2['claude']['outcome']['stop_reason'], 'cleanup_confirmed': r2['claude']['cleanup_confirmed'],
        'permission_requests': len(permission_requests('r2')), 'wrong_option_rejected': True,
        'x_txt': (project / 'x.txt').read_text(), 'y_exists': (project / 'y.txt').exists(),
        'final_message': r2['claude']['outcome']['final_message'],
    }
    assert result['r2']['cleanup_confirmed'] and not result['r2']['y_exists']
    for _ in range(20):
        pump()
    # R3: cancel during a foreground command.
    send('/worker run claude r3 Run ./wait.sh with the Bash tool in the foreground (not in background, timeout 600000 ms; it takes about 5 minutes) and then reply with its output.')
    wait(lambda: any(cmd == '/bin/sh ./wait.sh' for _, cmd in processes()))
    wait_pid = next(pid for pid, cmd in processes() if cmd == '/bin/sh ./wait.sh')
    send('/worker cancel')
    wait(lambda: (r := record('r3')) is not None and r['status'] not in ('running', 'pending'), 120)
    r3 = record('r3')
    result['r3'] = {
        'status': r3['status'], 'termination': r3['claude']['outcome']['termination'],
        'stop_reason': r3['claude']['outcome']['stop_reason'], 'cleanup_confirmed': r3['claude']['cleanup_confirmed'],
        'wait_pid': wait_pid, 'wait_alive_after': any(pid == wait_pid for pid, _ in processes()),
    }
    assert result['r3']['termination'] == 'cancelled' and result['r3']['cleanup_confirmed']
    assert not result['r3']['wait_alive_after']
    for _ in range(8):
        pump()
    send('exit')
    wait(lambda: proc.poll() is not None, 30)
    result['outcome'] = 'passed'
finally:
    (root / 'tui-transcript.ansi').write_bytes(transcript)
    (root / 'tui-summary.json').write_text(json.dumps(result, indent=2))
    print(json.dumps(result, indent=2))
    if proc.poll() is None:
        os.killpg(proc.pid, signal.SIGTERM)
        proc.wait(timeout=5)
    os.close(master)
