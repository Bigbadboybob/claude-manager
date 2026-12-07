"""Lease-only fake Claude-style PTY: record each submitted fake prompt."""
import json
import os
import sys
import termios
import time
import tty

path = sys.argv[1]
tty.setraw(sys.stdin.fileno(), termios.TCSANOW)
with open(path + '.pid', 'w', encoding='utf-8') as stream:
    stream.write(str(os.getpid()))
os.write(1, b'\x1b[>1u\x1b[?2004hready\r\n')
buffer = b''
while True:
    data = os.read(0, 65536)
    if not data:
        break
    with open(path + '.bytes.jsonl', 'a', encoding='utf-8') as stream:
        stream.write(json.dumps({'pid': os.getpid(), 'at': time.time(), 'hex': data.hex()}) + '\n')
        stream.flush()
    buffer += data
    while b'\x1b[13u' in buffer:
        body, buffer = buffer.split(b'\x1b[13u', 1)
        with open(path, 'a', encoding='utf-8') as stream:
            stream.write(json.dumps({'pid': os.getpid(), 'at': time.time(), 'body': body.decode('utf-8', 'replace')}) + '\n')
            stream.flush()
            os.fsync(stream.fileno())
        if os.environ.get('CM_FAKE_QUIET') != '1':
            os.write(1, b'submitted\r\n')
