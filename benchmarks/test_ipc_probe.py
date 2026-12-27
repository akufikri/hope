import importlib.util
import json
import socket
import struct
import tempfile
import threading
import unittest
from pathlib import Path
from unittest.mock import MagicMock, patch

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("hope_ipc_probe", HERE / "ipc_probe.py")
probe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(probe)


class IpcProbeTest(unittest.TestCase):
    def test_round_trips_validate_response_and_handle_fragmented_frames(self):
        with tempfile.TemporaryDirectory(prefix="hope-ipc-test-", dir="/tmp") as directory:
            path = str(Path(directory) / "s")
            requests = []
            failures = []
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as server:
                server.bind(path)
                server.listen(1)
                server.settimeout(5)

                def serve():
                    try:
                        connection, _ = server.accept()
                        with connection:
                            connection.settimeout(5)
                            for _ in range(3):
                                size = struct.unpack(">I", probe.read_exact(connection, 4))[0]
                                request = json.loads(probe.read_exact(connection, size))
                                requests.append(request)
                                reply = json.dumps({"version": 1, "request_id": request["request_id"],
                                                    "result": {"server": "test"}}).encode()
                                wire = struct.pack(">I", len(reply)) + reply
                                connection.sendall(wire[:2])
                                connection.sendall(wire[2:])
                    except Exception as exc:
                        failures.append(exc)

                thread = threading.Thread(target=serve)
                thread.start()
                try:
                    result = probe.measure(path, 3, 128)
                finally:
                    thread.join(timeout=5)
                self.assertFalse(thread.is_alive())
                self.assertEqual(failures, [])
            self.assertEqual(len(requests), 3)
            self.assertEqual(len(requests[0]["params"]["capabilities"][0]), 128)
            self.assertEqual(result["wire_and_server_round_trip"]["count"], 3)
            self.assertIsNone(result["critical_path_overhead_percent"])
            self.assertGreater(result["request_bytes_min"], 128)

    def test_rejects_wrong_response_id(self):
        response = json.dumps({"version": 1, "request_id": "wrong", "result": {}}).encode()
        connection = MagicMock()
        connection.recv.side_effect = [struct.pack(">I", len(response)), response]
        context = MagicMock()
        context.__enter__.return_value = connection
        with patch.object(probe.socket, "socket", return_value=context), \
             self.assertRaisesRegex(ValueError, "unsuccessful hello"):
            probe.measure("/unused", 1, 0)

    def test_partial_frame_and_invalid_arguments_fail(self):
        left, right = socket.socketpair()
        try:
            right.sendall(b"ab")
            right.close()
            with self.assertRaises(EOFError):
                probe.read_exact(left, 4)
        finally:
            left.close()
            right.close()
        with self.assertRaises(ValueError):
            probe.measure("/unused", 0, 0)
        with self.assertRaises(ValueError):
            probe.measure("/unused", 1, 65537)


if __name__ == "__main__":
    unittest.main()
