"""Windows GUI starter smoke test. Only touches an isolated workspace and its own processes."""
import argparse, ctypes, json, os, socket, struct, subprocess, tempfile, time
from pathlib import Path
from urllib.request import build_opener, ProxyHandler
from ctypes import wintypes as W

def check(binary):
    b=binary.read_bytes()
    nt=struct.unpack_from("<I",b,0x3c)[0]
    assert b[nt:nt+4]==b'PE\0\0'
    assert struct.unpack_from('<H',b,nt+24+68)[0]==2, 'expected Windows GUI subsystem'
    client=build_opener(ProxyHandler({}))
    with tempfile.TemporaryDirectory(prefix='lizi-launch-') as folder, socket.socket() as busy:
        busy.bind(('127.0.0.1',0))
        busy.listen()
        port=busy.getsockname()[1]
        root=Path(folder)/'工作 台'
        root.mkdir()
        env={k:v for k,v in os.environ.items() if k.upper() in ('PATH','SYSTEMROOT','TEMP','TMP','USERPROFILE','WINDIR','COMSPEC','PATHEXT','SYSTEMDRIVE','LOCALAPPDATA')}
        cmd=[str(binary),'--workspace',str(root),'--port',str(port),'--no-open']
        proc=subprocess.Popen(cmd,env=env,cwd=root)
        try:
            for _ in range(125):
                assert proc.poll() is None, 'primary launcher exited'
                try:
                    ep=json.loads((root/'.lizi/studio-endpoint.json').read_text(encoding='utf8'))
                    url='http://127.0.0.1:'+str(ep['port'])
                    with client.open(url+'/api/health',timeout=1) as r: health=json.load(r)
                    break
                except (ValueError, OSError):time.sleep(.10)
            else:raise RuntimeError('timed out waiting for health')
            assert ep['port']>port and health['service']=='lizi-studio' and health['ok']
            assert health['instance_id']==ep['instance_id'] and health['version']=='2.0.0'
            assert subprocess.run(cmd,env=env,cwd=root,timeout=12).returncode==0
            with client.open(url+'/api/health',timeout=2) as r: assert json.load(r)==health
            assert proc.poll() is None
            print('PASS PE GUI, busy port',port,'->',ep['port'],'health and single instance')
            user=ctypes.windll.user32
            user.FindWindowExW.argtypes=[W.HWND,W.HWND,W.LPCWSTR,W.LPCWSTR]
            user.FindWindowExW.restype=W.HWND
            user.PostMessageW.argtypes=[W.HWND,W.UINT,W.WPARAM,W.LPARAM]
            user.GetWindowThreadProcessId.argtypes=[W.HWND,ctypes.POINTER(W.DWORD)]
            h=None
            while True:
                h=user.FindWindowExW(None,h,'LiziStudioTrayWindow',None)
                assert h, 'tray window not registered'
                owner=W.DWORD()
                user.GetWindowThreadProcessId(h,ctypes.byref(owner))
                if owner.value==proc.pid:break
            assert user.PostMessageW(h,0x10,0,0)
            assert proc.wait(timeout=10)==0
            with socket.socket() as probe:
                probe.settimeout(1)
                assert probe.connect_ex(('127.0.0.1',ep['port']))!=0
            print('PASS tray window close and listener release')
        finally:
            if proc.poll() is None:proc.terminate();proc.wait(timeout=5)

if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('--bin',type=Path,required=True)
    args=parser.parse_args()
    if os.name=='nt':check(args.bin.resolve())
    else: print('SKIP Windows starter')
