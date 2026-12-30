"""Local-only transport fixture. Rust supplies both production argv vectors."""
import array
import os
import socket
import subprocess
import sys

split = sys.argv.index('::control::')
game, helper = sys.argv[1:split], sys.argv[split+1:]
python = ['/usr/bin/python3', '-I', '-S', '-B', '-c']
inside = '''
import array, os, socket, sys
assert os.getenv('XODUS_BRIDGE_KEY') == 'inert-canary'
assert os.pread(83, 4, 0) == b'view'
peer = socket.socket(fileno=84)
peer.settimeout(45)
data, anc, *_ = peer.recvmsg(1, socket.CMSG_SPACE(4))
assert data == b'f' and anc[0][:2] == (socket.SOL_SOCKET, socket.SCM_RIGHTS)
assert os.pread(array.array('i', anc[0][2])[0], 4, 0) == b'view'
with socket.socket(socket.AF_UNIX) as ctl:
    ctl.bind('control.sock')
    ctl.listen(1)
    ctl.settimeout(60)
    with socket.create_connection(('127.0.0.1', int(sys.argv[1])), 10) as tcp:
        tcp.sendall(b'ready')
    conn, _ = ctl.accept()
    conn.settimeout(10)
    assert conn.recv(1) == b'k'
    conn.close()
'''
stop = '''
import socket
with socket.socket(socket.AF_UNIX) as ctl:
    ctl.settimeout(10)
    ctl.connect('control.sock')
    ctl.sendall(b'k')
'''
with socket.socket() as tcp, open('image', 'w+b') as image:
    tcp.bind(('127.0.0.1', 0))
    tcp.listen(1)
    tcp.settimeout(60)
    image.write(b'view')
    image.flush()
    parent, child = socket.socketpair()
    os.dup2(image.fileno(), 83)
    os.dup2(child.fileno(), 84)
    # Simulate a host prefix attempting to enable Valve environment dumps.
    os.environ.update(SRT_LOG='debug', DEBUG_INVOCATION='1', G_MESSAGES_DEBUG='all')
    proc = subprocess.Popen([*game, *python, inside, str(tcp.getsockname()[1])], pass_fds=(83, 84))
    try:
        parent.sendmsg([b'f'], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array('i', [83]))])
        conn, _ = tcp.accept()
        with conn:
            conn.settimeout(10)
            assert conn.recv(5, socket.MSG_WAITALL) == b'ready'
        assert proc.poll() is None
        subprocess.run([*helper, *python, stop], check=True, timeout=45)
        assert proc.wait(timeout=45) == 0
        subprocess.run([*helper, '/bin/true'], check=True, timeout=45)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
