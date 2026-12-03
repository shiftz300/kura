"""python3 tests/wifi_tool.py — firmware USB protocol tests using a fake serial port."""
from collections import deque
from pathlib import Path
import sys
import unittest
from unittest.mock import patch
import warnings

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools"))
import kura_wifi as wifi

OK = b"command errno=0\n"
STATS = [b'NODE {"v":1,"online":0}\n', OK]
SECRET = b"a1"*32
PSK = b"b2"*16
AP = b"SSID=Kura-CYD WPA2=" + PSK + b"\n"
OBJECT = b"OBJECT_READY ip=192.168.4.1 port=9042 max_bytes=16777216 key=" + SECRET + b"\n"
FILE = b"FILE_READY ip=192.168.4.1 port=9042\n"


class Serial:
    def __init__(self, script):
        self.script = deque(script)
        self.reads = deque()
        self.writes = []

    def reset_input_buffer(self):
        self.reads.clear()

    def write(self, data):
        self.writes.append(data)
        expected, replies = self.script.popleft()
        assert data == expected
        self.reads.extend(replies)
        return len(data)

    def read_until(self, _end, _limit):
        return self.reads.popleft() if self.reads else b""


class WifiToolTests(unittest.TestCase):
    def test_all_four_modes_and_utf8(self):
        for mode in ("ap", "sta"):
            for path in (None, "/my file/测.bin"):
                suffix = b"-lan 74657374 7370616365206b6579" if mode == "sta" else b""
                wire = ((b"objects" if path is None else b"serve") + suffix +
                        (b" " + path.encode() if path is not None else b"") + b"\n")
                command = wifi.start_request(mode, path, "test", "space key")
                self.assertEqual(command, wire)
                reply = ([AP] if mode == "ap" else []) + [FILE if path else OBJECT[:29]]
                if path is None:
                    reply.append(OBJECT[29:])  # fragmented UART read
                uart = Serial([(b"stats\n", STATS), (command, reply + [OK])])
                self.assertEqual(wifi.start_service(uart, command, mode, bool(path)),
                                 ("192.168.4.1:9042", PSK.decode() if mode == "ap" else None,
                                  None if path else SECRET.decode()))

    def test_stop_is_explicit_and_boot_only_retries_stats(self):
        uart = Serial([(b"stats\n", [b"Kura ready. USB\n"]),
                       (b"stats\n", STATS + STATS), (b"stop\n", [OK]),
                       (b"objects\n", [AP, OBJECT, OK])])
        wifi.start_service(uart, b"objects\n", "ap", False, stop_first=True)
        self.assertEqual(uart.writes, [b"stats\n", b"stats\n", b"stop\n", b"objects\n"])
        uart = Serial([(b"stats\n", STATS), (b"objects\n", [b"command errno=16\n"])])
        with self.assertRaisesRegex(RuntimeError, "--stop-first"):
            wifi.start_service(uart, b"objects\n", "ap", False)
        self.assertNotIn(b"stop\n", uart.writes)

    def test_hidden_password_cannot_fall_back_to_echo(self):
        def fallback(_):
            warnings.warn("would echo", wifi.getpass.GetPassWarning)
        with patch.object(wifi.getpass, "getpass", side_effect=fallback):
            with self.assertRaisesRegex(ValueError, "interactive terminal"):
                wifi.hidden_password()

    def test_saved_settings_preserve_utf8_and_warn_on_persistence_failure(self):
        ssid = "家庭 Wi-Fi"
        command = wifi.start_request("sta", ssid=ssid, password="eight keys", remember=True)
        self.assertEqual(command, b"objects-lan-save " + ssid.encode().hex().encode() +
                         b" " + b"eight keys".hex().encode() + b"\n")
        self.assertEqual(wifi.start_request("sta", saved=True), b"objects-saved\n")
        for mode, path in [("ap", None), ("sta", "/file")]:
            with self.assertRaises(ValueError):
                wifi.start_request(mode, path, saved=True)
        uart = Serial([(b"stats\n", STATS), (command, [OBJECT, b"WIFI_SETTINGS errno=5\n", OK])])
        with patch.object(sys, "stderr") as stderr:
            self.assertEqual(wifi.start_service(uart, command, "sta", False)[0], "192.168.4.1:9042")
            stderr.write.assert_any_call("Connected, but could not save Wi-Fi settings (errno=5).")

    def test_rejects_injection_oversized_fields_and_missing_ack(self):
        for path in ("relative", "/a\nb", "/a\0b", "/" + "汉"*85):
            with self.assertRaises(ValueError):
                wifi.start_request("ap", path)
        for ssid, password in [("", "password"), ("汉"*11, "password"), ("name", "short"), ("name", "x"*64)]:
            with self.assertRaises(ValueError):
                wifi.start_request("sta", None, ssid, password)
        uart = Serial([(b"stats\n", STATS), (b"objects\n", [AP, OBJECT])])
        with self.assertRaises(TimeoutError):
            wifi.start_service(uart, b"objects\n", "ap", False, timeout=.005)
        uart = Serial([(b"stats\n", STATS), (b"objects\n", [AP, OK])])
        with self.assertRaisesRegex(RuntimeError, "connection details"):
            wifi.start_service(uart, b"objects\n", "ap", False)


if __name__ == "__main__":
    unittest.main()
