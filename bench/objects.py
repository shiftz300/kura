"""Exercise an authenticated KOW1 object on the CYD through the actual LAN and microSD."""
import argparse
import csv
import getpass
import hashlib
import hmac
import os
from pathlib import Path
import secrets
import socket
import struct
import subprocess
import tempfile
import time
import zlib

import serial
from lan import command, fields, reset

HEADER = struct.Struct("!4sBBBBQQQQIHH")


def start(uart, credentials):
    uart.write(b"objects-lan " + credentials + b"\n")
    end = time.monotonic() + 45
    info = None
    while time.monotonic() < end:
        line = uart.readline().decode("ascii", "replace").strip()
        if line.startswith("OBJECT_READY "):
            info = fields(line)
        if line.startswith("command errno="):
            if line != "command errno=0" or not info:
                raise RuntimeError("object service failed: " + line)
            return (info["ip"], int(info["port"])), bytes.fromhex(info["key"])
    raise TimeoutError("object service did not start")


class Session:
    def __init__(self, endpoint, secret, name):
        self.endpoint, self.secret, self.name = endpoint, secret, name
        self.sock = socket.socket(type=socket.SOCK_DGRAM)
        self.sock.connect(endpoint)
        self.sock.settimeout(.5)

    def request(self, op, tx=0, generation=0, arg=0, crc=0, data=b"", wrong_key=False):
        name = self.name.encode()
        ident = secrets.randbits(63)+1
        raw = HEADER.pack(b"KOW1", op, 0, len(name), 0, ident, tx, generation, arg, crc, len(data), 0) + name + data
        key = secrets.token_bytes(32) if wrong_key else self.secret
        packet = raw + hmac.digest(key, raw, "sha256")[:16]
        for _ in range(6):
            self.sock.send(packet)
            try:
                reply = self.sock.recv(1200)
            except socket.timeout:
                if wrong_key:
                    return None
                continue
            body, tag = reply[:-16], reply[-16:]
            if not hmac.compare_digest(tag, hmac.digest(self.secret, body, "sha256")[:16]):
                raise ValueError("bad reply tag")
            magic, cmd, status, keylen, _, rid, transaction, rev, value, checksum, size, _ = HEADER.unpack_from(body)
            if rid != ident:
                continue
            assert (magic,cmd,transaction,body[48:48+keylen],len(body)) == (b"KOW1",op|128,tx,name,48+keylen+size)
            return status,rev,value,checksum
        raise TimeoutError("no authenticated reply")


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("port")
    ap.add_argument("csv",type=Path)
    ap.add_argument("--client",type=Path,default=Path("target/release/kura"))
    ap.add_argument("--fixture-bytes", type=int, default=1024*1024+37)
    ap.add_argument("--test-timeout", action="store_true", help="also leave a staged replacement idle for 62 seconds")
    args = ap.parse_args()
    if not 1 <= args.fixture_bytes <= 16*1024**2:
        ap.error("fixture must be between 1 byte and 16 MiB")
    credentials = " ".join(getpass.getpass(k).encode().hex() for k in ("Wi-Fi SSID: ", "Wi-Fi passphrase: ")).encode()
    uart = serial.Serial(baudrate=115200,timeout=.2)
    uart.port = args.port
    uart.dtr = uart.rts = False
    name = "test-"+secrets.token_hex(6)
    with uart, tempfile.TemporaryDirectory() as tmp, args.csv.open("x",newline="") as out:
        log = csv.writer(out,lineterminator="\n")
        log.writerow(["operation","bytes","elapsed_ms","result"])
        def ok(op, n=0, start=None):
            ms = round((time.monotonic()-start)*1000,2) if start is not None else ""
            log.writerow([op,n,ms,"ok"])
            out.flush()
            print(op,n,ms,flush=True)
        def cli(*parts):
            env=dict(os.environ,KURA_OBJECT_KEY=session.secret.hex())
            proc=subprocess.run([args.client,"object",f"{session.endpoint[0]}:{session.endpoint[1]}",*parts],
                                check=True,env=env,capture_output=True,text=True,timeout=180)
            return fields(proc.stdout)
        reset(uart)
        session=Session(*start(uart, credentials),name)
        try:
            assert cli("stat",name)["exists"] == "false"
            assert session.request(1,wrong_key=True) is None
            ok("unknown-key-and-unauthenticated")
            path=Path(tmp)/"source"
            data=secrets.token_bytes(args.fixture_bytes)
            path.write_bytes(data)
            t=time.monotonic()
            put=cli("put",name,path)
            assert put["sha256"] == hashlib.sha256(data).hexdigest()
            ok("put-commit-and-readback",len(data),t)
            rev=int(put["generation"])
            dest=Path(tmp)/"received"
            t=time.monotonic()
            cli("get",name,dest)
            assert dest.read_bytes()==data
            ok("get-verified",len(data),t)
            tx=secrets.randbits(63)+1
            block=secrets.token_bytes(1024)
            msg=block+b"abc"
            crc=zlib.crc32(msg)
            assert session.request(3,tx,rev,len(msg),crc)[0]==0
            assert session.request(4,tx,arg=1024,data=msg[-3:])[0]==5
            for _ in range(2):
                assert session.request(4,tx,data=block)[0]==0
            assert session.request(1)[1]==rev
            assert session.request(6,tx)[0]==0
            assert session.request(1)[1]==rev
            ok("out-of-order-replay-abort")
            tx+=1
            assert session.request(3,tx,rev,len(msg),crc^1)[0]==0
            assert session.request(4,tx,data=block)[0]==0
            assert session.request(4,tx,arg=1024,data=msg[-3:])[0]==0
            assert session.request(5,tx)[0]==6
            assert session.request(1)[1]==rev
            session.request(6,tx)
            ok("bad-crc-preserves-old-generation")
            tx+=1
            assert session.request(3,tx,rev,len(msg),crc)[0]==0
            assert session.request(4,tx,data=block)[0]==0
            assert session.request(4,tx,arg=1024,data=msg[-3:])[0]==0
            committed=session.request(5,tx)
            assert committed[0]==0 and committed[1]!=rev and committed[2:]==(len(msg),crc)
            assert session.request(5,tx)==committed
            assert session.request(2,generation=rev,crc=1)[0]==4
            assert session.request(3,tx+1,rev,0,0)[0]==4
            ok("duplicate-commit-and-generation-conflict",len(msg))
            if args.test_timeout:
                assert session.request(3,tx+1,committed[1],len(msg),crc)[0]==0
                assert session.request(4,tx+1,data=block)[0]==0
                t=time.monotonic()
                time.sleep(62)
                assert session.request(4,tx+1,arg=1024,data=msg[-3:])[0]==4
                assert session.request(1)[1]==committed[1]
                ok("idle-disconnect-preserves-committed-generation",len(msg),t)
            # Replace once more to recycle the large inactive slot, then restart.
            path.write_bytes(b"persistent Kura fixture")
            final=cli("put",name,path)
            command(uart,b"stop",10)
            session.sock.close()
            reset(uart)
            session=Session(*start(uart, credentials),name)
            retrieved=Path(tmp)/"after-reboot"
            info=cli("get",name,retrieved)
            assert info["generation"]==final["generation"] and retrieved.read_bytes()==path.read_bytes()
            ok("reboot-and-read-committed-generation",len(path.read_bytes()))
        finally:
            session.sock.close()
            command(uart,b"stop",15)


if __name__ == "__main__":
    main()
