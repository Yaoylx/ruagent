"""Drive the actual terminal UI against an isolated native Pi fixture."""
import argparse, fcntl, json, os, pathlib, pty, select, signal, struct, subprocess, termios, time
parser = argparse.ArgumentParser()
parser.add_argument('--fixture', required=True)
parser.add_argument('--binary', required=True)
parser.add_argument('--build', required=True)
args = parser.parse_args()
root = pathlib.Path(args.fixture).resolve()
project = root / 'project'
home = root / 'ruagent'
summary = json.loads((root / 'summary.json').read_text())
config = home / 'config.toml'
text = config.read_text()
import re
text = re.sub(r'^buildManifest = .*$', 'buildManifest = ' + json.dumps(str(pathlib.Path(args.build).resolve())), text, flags=re.M)
config.write_text(text)
extension = project / '.pi/extensions/choice.ts'
extension.write_text("""
import {writeFileSync} from 'node:fs'; import {join} from 'node:path';
export default function(pi) {
 const save=(ctx,name,value)=>{writeFileSync(join(ctx.cwd,name),String(value));ctx.ui.notify(name+'='+value);};
 pi.registerCommand('choose', {handler: async (_,ctx)=>save(ctx,'tui-selected',await ctx.ui.select('Choose for TUI',['first','second']))});
 pi.registerCommand('confirm-probe', {handler: async (_,ctx)=>save(ctx,'tui-confirmed',await ctx.ui.confirm('Confirm for TUI','Pick No'))});
 pi.registerCommand('input-probe', {handler: async (_,ctx)=>save(ctx,'tui-input',await ctx.ui.input('Input for TUI','type text'))});
 pi.registerCommand('editor-probe', {handler: async (_,ctx)=>save(ctx,'tui-editor',await ctx.ui.editor('Editor for TUI','prefilled'))});
 pi.registerCommand('dismiss-probe', {handler: async (_,ctx)=>save(ctx,'tui-dismissed',await ctx.ui.input('Dismiss for TUI'))});
}
""")
# Use the same pinned build that created the binding: changed builds are deliberately rejected.
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 45, 160, 0, 0))
env = dict(os.environ, RUAGENT_HOME=str(home), TERM='xterm-256color', XAI_API_KEY='probe-unused-no-network')
proc = subprocess.Popen([str(pathlib.Path(args.binary).resolve()), 'new'], cwd=project, env=env, stdin=slave, stdout=slave, stderr=slave, start_new_session=True)
os.close(slave)
transcript = bytearray()
def pump():
    ready, _, _ = select.select([master], [], [], .05)
    if ready:
        try:
            chunk = os.read(master, 65536)
            transcript.extend(chunk)
            if b'\x1b[6n' in chunk: os.write(master,b'\x1b[1;1R')
        except OSError: pass
def wait(check, timeout=20):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        pump()
        if check(): return
        if proc.poll() is not None: raise AssertionError('UI exited early')
    raise AssertionError('Timed out waiting for terminal action')
def send(command):
    # Bracketed paste keeps a command together while UI rendering continues.
    os.write(master, b'\x1b[200~' + command.encode() + b'\x1b[201~\r')
def records():
    return [json.loads(path.read_text()) for path in home.glob('projects/*/tasks/*.json')]
def latest(operation):
    found = [record for record in records() if record['request'].get('pi_operation',{}).get('operation') == operation]
    return max(found,key=lambda r:r['created_at_ms']) if found else None
try:
    wait(lambda: b'\x1b[?1049h' in transcript)
    for _ in range(10): pump()
    source = summary['nextTask']
    existing = {record['task_id'] for record in records()}
    send('/worker inspect ' + source)
    wait(lambda: (r:=latest('inspect')) is not None and r['task_id'] not in existing and r['status'] == 'completed')
    for _ in range(8): pump()
    cases=[('/choose','ChooseforTUI','/worker select q1 choice-1','tui-selected','second'),
           ('/confirm-probe','ConfirmforTUI','/worker select q1 no','tui-confirmed','false'),
           ('/input-probe','InputforTUI','/worker answer q1 native input\nsecond line','tui-input','native input\nsecond line'),
           ('/editor-probe','EditorforTUI','/worker answer q1 replaced\neditor content','tui-editor','replaced\neditor content'),
           ('/dismiss-probe','DismissforTUI','/worker dismiss q1','tui-dismissed','undefined')]
    for command,title,answer,file,expected in cases:
        prior={record['task_id'] for record in records()}
        mark=len(transcript)
        send('/worker command '+command)
        wait(lambda: title in re.sub(r'\s+', '', re.sub(r'\x1b\[[0-?]*[ -/]*[@-~]', '', transcript[mark:].decode(errors='replace'))))
        send(answer)
        wait(lambda: (project/file).exists())
        assert (project/file).read_text()==expected
        wait(lambda: (r:=latest('command')) is not None and r['task_id'] not in prior and r['status']=='needs_review')
        for _ in range(8): pump()
    # Thinking selection is performed while idle and persists in the native session.
    prior={record['task_id'] for record in records()}
    send('/worker config thought_level low')
    wait(lambda: (r:=latest('configure')) is not None and r['task_id'] not in prior and r['status']=='completed')
    options=latest('configure')['pi']['control_result']['configOptions']
    assert next(option for option in options if option['id']=='thought_level')['currentValue']=='low'
    for _ in range(8): pump()
    before_count=int((project/'dispatch-count').read_text())
    send('/worker command /hold')
    wait(lambda: (project/'dispatch-count').read_text() == str(before_count+1))
    send('/worker cancel')
    wait(lambda: (r:=latest('command')) is not None and r['status'] == 'interrupted' and r['pi']['cleanup_confirmed'])
    for _ in range(8): pump()
    send('exit')
    wait(lambda: proc.poll() is not None)
    assert proc.returncode == 0
    summary['nextTask'] = latest('command')['task_id']
    (root/'summary.json').write_text(json.dumps(summary,indent=2))
    result={'outcome':'passed','selection':'second','cancel':'interrupted','cleanup':True,'actualTerminalUI':True,'input':'multiline','editor':'multiline','confirm':'no','dismiss':'cancelled','thinking':'low'}
    (root/'tui-summary.json').write_text(json.dumps(result,indent=2))
    print(json.dumps(result))
finally:
    (root/'tui-transcript.ansi').write_bytes(transcript)
    if proc.poll() is None: os.killpg(proc.pid, signal.SIGTERM); proc.wait(timeout=5)
    os.close(master)
