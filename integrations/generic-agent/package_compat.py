"""Build a complete compatible GA source distribution from reviewed local changes."""
import argparse
import hashlib
import io
import json
from pathlib import Path
import subprocess
import tarfile
import tempfile

parser=argparse.ArgumentParser()
parser.add_argument('--ga-root',type=Path,required=True)
parser.add_argument('--out',type=Path,required=True)
args=parser.parse_args()
source=args.ga_root.resolve();out=args.out.resolve();out.mkdir(parents=True,exist_ok=True)
integration=Path(__file__).resolve().parent
pin=json.loads((integration/'upstream.json').read_text())
commit=pin['commit']
temporary=tempfile.TemporaryDirectory(prefix='ga-release-')
prepared=Path(temporary.name)
raw=subprocess.check_output(['git','archive',commit],cwd=source)
with tarfile.open(fileobj=io.BytesIO(raw)) as tar:tar.extractall(prepared,filter='data')
subprocess.run(['git','apply','--check',str(integration/pin['patch'])],cwd=prepared,check=True)
subprocess.run(['git','apply',str(integration/pin['patch'])],cwd=prepared,check=True)
source=prepared
paths=sorted(str(p.relative_to(source)) for p in source.rglob('*') if p.is_file())
data={}
for name in paths:
    p=source/name
    if not p.is_file():continue
    assert name not in ['mykey.py','mykey.json','assets/tmwd_cdp_bridge/config.js']
    assert not name.startswith(('temp/','.venv/','node_modules/'))
    data[name]=p.read_bytes()
manifest={'format':1,'upstreamRepository':'https://github.com/lsdefine/GenericAgent','upstreamCommit':commit,
          'compatibilityVersion':'0.2.0','browserExtensionVersion':'2.2.0',
          'files':{name:hashlib.sha256(content).hexdigest() for name,content in data.items()}}
manifest_bytes=(json.dumps(manifest,sort_keys=True,indent=2)+'\n').encode()
build=hashlib.sha256(manifest_bytes).hexdigest()[:16]
directory='genericagent-ruagent-0.2.0-'+build
archive=out/(directory+'.tar.gz')
readme='''# GenericAgent ACP compatibility distribution

This is a compatible source distribution derived from lsdefine/GenericAgent.
See RUAGENT_COMPAT.json for the upstream commit and source hashes. LICENSE is
the upstream MIT license. The source includes native ACP outcome/input support,
strict browser target/unknown-result handling and extension 2.2.0 using one CDP
evaluation per operation. It preserves GA's model/tool/memory execution.

Install into a dedicated directory with Python 3.10–3.13:

    python3 -m venv .venv
    .venv/bin/python -m pip install -e .
    .venv/bin/python assets/configure_mykey.py

Install the supplied assets/tmwd_cdp_bridge directory as an unpacked extension
in the actual Chrome/Chromium profile you want GA to use. If updating an existing
installation, reload that extension so it runs the compatible source.

Start the shared browser driver separately from worker tasks:

    .venv/bin/python TMWebDriver.py

Run or configure this ACP command in ruagent:

    .venv/bin/python -u frontends/genericagent_acp_bridge.py

Set launchDirectory to this installation root. Model authentication and native
memory belong to this installation; browser login stays in the original profile.
This package contains no model credentials, browser data or user sessions.
Session continuation is available while the owning ruagent instance remains open;
cross-process session restoration is not advertised.
'''
data['RUAGENT_COMPAT.json']=manifest_bytes
data['RUAGENT_INSTALL.md']=readme.encode()
with tarfile.open(archive,'w:gz') as tar:
    for name,content in data.items():
        info=tarfile.TarInfo(directory+'/'+name);info.size=len(content);info.mode=0o644
        if name=='ga':info.mode=0o755
        tar.addfile(info,io.BytesIO(content))
digest=hashlib.sha256(archive.read_bytes()).hexdigest()
archive.with_suffix(archive.suffix+'.sha256').write_text(digest+'  '+archive.name+'\n')
print(json.dumps({'archive':str(archive),'sha256':digest,'files':len(data),'upstreamCommit':commit,'build':build},indent=2))
temporary.cleanup()
