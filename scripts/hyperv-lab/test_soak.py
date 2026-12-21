"""Exercise the guest checks without starting a VM or using a network."""

import io
import json
import socket
import unittest
from contextlib import redirect_stdout
from unittest.mock import patch

import soak_probe as probe


class GuestProbeTests(unittest.TestCase):
    def setUp(self):
        factory = patch.object(probe.socket, "socket")
        self.sock = factory.start().return_value.__enter__.return_value
        self.addCleanup(factory.stop)

    def test_tcp_dns_reads_fragmented_length_and_question(self):
        chunks = []

        def reply(frame):
            self.assertEqual(int.from_bytes(frame[:2], "big"), len(frame) - 2)
            response = frame[:4] + b"\x81\x83" + frame[6:]
            chunks.extend(response[i:i + 1] for i in range(len(response)))

        self.sock.sendall.side_effect = reply
        self.sock.recv.side_effect = lambda size: chunks.pop(0)
        self.assertEqual(probe.dns("tcp"), 3)

    def test_tcp_dns_eof_is_not_an_answer(self):
        self.sock.recv.side_effect = [b"\x00", b"\x40", b""]
        with self.assertRaises(EOFError):
            probe.dns("tcp")

    def test_udp_dns_rejects_wrong_id_truncation_failure_and_wrong_question(self):
        for offset, mask in [(0, 1), (2, 2), (3, 2), (14, 1)]:
            with self.subTest(offset=offset):
                def reply(size):
                    data = bytearray(self.sock.send.call_args.args[0])
                    data[2] |= 128
                    data[offset] ^= mask
                    return bytes(data)

                self.sock.recv.side_effect = reply
                with self.assertRaises(ValueError):
                    probe.dns("udp")

    @patch.object(probe.socket, "gethostbyname", return_value="192.0.2.1")
    def test_udp_probe_requires_a_sent_packet_and_counts_any_reply(self, resolve):
        self.sock.send.side_effect = OSError()
        with self.assertRaises(OSError):
            probe.ordinary_udp()
        self.sock.send.side_effect = None
        self.sock.recv.side_effect = [socket.timeout(), b"unexpected"]
        self.assertEqual(probe.ordinary_udp(), "blocked")
        self.assertEqual(probe.ordinary_udp(), "received")

    def test_offline_results_have_no_false_exit_or_udp_success(self):
        output = io.StringIO()
        with (
            patch.object(probe, "dns", side_effect=TimeoutError()),
            patch.object(probe.socket, "gethostbyname", side_effect=socket.gaierror()),
            patch.object(probe, "https", side_effect=OSError("private detail")),
            patch.object(probe.subprocess, "check_output", return_value="UTC"),
            redirect_stdout(output),
        ):
            probe.main()
        report = json.loads(output.getvalue())
        self.assertNotIn("private detail", output.getvalue())
        for field in ["dns_tcp", "dns_udp", "system_dns", "exit_digest", "udp"]:
            self.assertNotIn(field, report)
            self.assertIn(field + "_error", report)


if __name__ == "__main__":
    unittest.main()
