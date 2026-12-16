"""Run with python3 test_clips.py after docker build -t audio-test ."""

import http.client
import json
import os
import subprocess
import tempfile
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

SOURCE = "/data/nginx/trey/live tape.mp3"
TRACK = "/clips/v1/trey/live%20tape.mp3"


def docker(*args, data=None):
    return subprocess.check_output(["docker", *args], input=data)


class Clips(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # Keep the real nginx entry point, but make the provider deterministic.
        fixtures = """
        location ^~ /phish.in/slow {
            rewrite ^ "/trey/live tape.mp3" break;
            limit_rate 80k;
        }
        location = /phish.in/bad.mp3 { return 200 "not audio"; }
        location = /phish.in/down.mp3 { return 503; }
        """
        config = Path(__file__).with_name("nginx.conf").read_text()
        directory = tempfile.TemporaryDirectory()
        cls.addClassCleanup(directory.cleanup)
        nginx = Path(directory.name) / "nginx.conf"
        nginx.write_text(config.replace("location ^~ /phish.in/", fixtures + "location ^~ /phish.in/"))
        cls.container = (
            docker(
                "run",
                "--rm",
                "-d",
                "-p",
                "127.0.0.1::80",
                "-v",
                f"{nginx}:/etc/nginx/nginx.conf:ro",
                os.getenv("AUDIO_IMAGE", "audio-test"),
            )
            .decode()
            .strip()
        )
        cls.addClassCleanup(docker, "rm", "-f", cls.container)
        cls.port = int(docker("port", cls.container, "80").split(b":")[-1])
        docker("exec", cls.container, "mkdir", "-p", "/data/nginx/trey")
        docker(
            "exec",
            cls.container,
            "ffmpeg",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "anoisesrc=seed=42:duration=12:sample_rate=44100",
            "-q:a",
            "2",
            "-write_xing",
            "0",
            SOURCE,
        )
        for _ in range(50):
            try:
                if cls.request("/clips/invalid")[0] == 400:
                    return
            except OSError:
                pass
            time.sleep(0.1)
        raise RuntimeError("Clip service did not start")

    @classmethod
    def request(cls, path, method="GET", **headers):
        conn = http.client.HTTPConnection("127.0.0.1", cls.port, timeout=10)
        try:
            conn.request(method, path, headers=headers)
            res = conn.getresponse()
            return res.status, res.headers, res.read()
        finally:
            conn.close()

    def decode(self, data):
        docker("exec", "-i", self.container, "sh", "-c", "cat >/tmp/audio.mp3", data=data)
        return docker(
            "exec", self.container, "ffmpeg", "-v", "error", "-i", "/tmp/audio.mp3", "-f", "s16le", "-"
        )

    def logs(self):
        lines = subprocess.check_output(["docker", "logs", self.container], stderr=subprocess.STDOUT)
        return [json.loads(line) for line in lines.splitlines() if line.startswith(b"{")]

    def test_concurrent_requests_share_a_seekable_clip(self):
        path = TRACK + "/1003-6003.mp3"
        with ThreadPoolExecutor(4) as pool:
            results = list(pool.map(self.request, [path] * 4))
        states = [h["X-Clip-Cache"] for _, h, _ in results]
        self.assertEqual(states.count("SOURCE"), 1)
        self.assertLessEqual(set(states), {"SOURCE", "WAIT", "HIT"})
        data = results[0][2]
        for status, headers, body in results:
            self.assertEqual(status, 200)
            self.assertEqual(headers["Content-Type"], "audio/mpeg")
            self.assertEqual(body, data)
        status, headers, body = self.request(path, "HEAD")
        self.assertEqual((status, int(headers["Content-Length"]), body), (200, len(data), b""))
        status, headers, body = self.request(path, Range="bytes=123-456")
        self.assertEqual((status, body), (206, data[123:457]))
        self.assertEqual(headers["Content-Range"], f"bytes 123-456/{len(data)}")
        seeks = [row for row in self.logs() if row.get("path") == path and row.get("status") == 206]
        self.assertEqual([row["upstream_status"] for row in seeks], ["0"])
        self.assertEqual(self.request(path, Range=f"bytes={len(data)}-")[0], 416)

        pcm = self.decode(data)
        second = 44100 * 2
        self.assertEqual(len(pcm), 5 * second)
        # Without an encoder delay tag the decoder may differ by one frame.
        original = self.request("/trey/live%20tape.mp3")[2]
        offset = self.decode(original).find(pcm[second : 4 * second])
        self.assertAlmostEqual(offset, 2 * second, delta=1152 * 2)

    def test_xing_without_lame_tag(self):
        docker(
            "exec",
            self.container,
            "ffmpeg",
            "-v",
            "error",
            "-i",
            SOURCE,
            "-c",
            "copy",
            "/data/nginx/trey/xing.mp3",
        )
        status, _, body = self.request(TRACK.replace("live%20tape", "xing") + "/1000-6000.mp3")
        self.assertEqual(status, 200)
        original = self.decode(self.request("/trey/xing.mp3")[2])
        second = 44100 * 2  # mono, signed 16-bit PCM
        self.assertEqual(self.decode(body), original[second : 6 * second])

    def test_concurrent_misses_share_only_the_same_recording(self):
        warm = TRACK + "/0-5000.mp3"
        self.assertEqual(self.request(warm, "HEAD")[0], 200)
        recordings = [f"/phish.in/slow{i}.mp3" for i in range(3)]
        urls = [f"/clips/v1{path}/0-5000.mp3" for path in recordings]
        with ThreadPoolExecutor(64) as clients:
            pending = [clients.submit(self.request, urls[i % 3], "HEAD") for i in range(64)]
            # Each distinct recording should be in flight before the first completes.
            for _ in range(50):
                writing = docker("exec", self.container, "ls", "/data/nginx/phish.in/.nginx-tmp")
                if len(writing.splitlines()) == len(recordings):
                    break
                time.sleep(0.02)
            else:
                self.fail("the three recordings never downloaded concurrently")
            self.assertEqual(self.request(warm, "HEAD")[1]["X-Clip-Cache"], "HIT")
            self.assertEqual(
                self.request(TRACK + "/5500-10500.mp3", "HEAD")[1]["X-Clip-Cache"], "SOURCE"
            )
            self.assertFalse(any(job.done() for job in pending))
            replies = [job.result() for job in pending]
        self.assertEqual([s for s, _, _ in replies], [200] * len(replies))
        self.assertEqual(sum(h["X-Clip-Cache"] == "MISS" for _, h, _ in replies), len(recordings))
        # Normal playback must find a complete recording, even after a clip HEAD.
        for path in recordings:
            docker("exec", self.container, "cmp", SOURCE, "/data/nginx" + path)

    def test_invalid_recording_is_not_published(self):
        path = "/clips/v1/phish.in/bad.mp3/0-5000.mp3"
        status, headers, _ = self.request(path)
        self.assertEqual((status, headers["X-Clip-Error"]), (422, "invalid_audio"))
        self.assertNotIn(b"bad.mp3", docker("exec", self.container, "ls", "/data/nginx/phish.in"))

    def test_distinct_ranges_and_equivalent_url_encodings(self):
        first = self.request(TRACK + "/0-5000.mp3")[2]
        status, _, encoded = self.request(TRACK + "/0%2D5000.mp3")
        self.assertEqual(status, 200)
        self.assertEqual(first, encoded)
        self.assertNotEqual(first, self.request(TRACK + "/5000-10000.mp3")[2])

    def test_error_codes_are_safe_to_return_and_search_in_logs(self):
        first = TRACK + "/0-5000.mp3"
        self.assertEqual(self.request(first, "HEAD")[0], 200)
        cases = [
            (first + "?extra=1", 400, "unexpected_clip_query"),
            (TRACK + "/5000-4000.mp3", 400, "invalid_clip_range"),
            (TRACK + "/00-5000.mp3", 400, "invalid_clip_range"),
            (TRACK + "/0-5000", 400, "invalid_clip_range"),
            (first.replace("trey", "unknown"), 400, "unsupported_provider"),
            (first.replace("live%20tape", "missing"), 404, "recording_not_found"),
            (TRACK + "/14000-20000.mp3", 422, "clip_start_out_of_range"),
            (TRACK + "/9000-16000.mp3", 422, "clip_duration_mismatch"),
            ("/clips/v1/phish.in/down.mp3/0-5000.mp3", 502, "provider_request"),
        ]
        for path, status, reason in cases:
            with self.subTest(path=path):
                actual, headers, body = self.request(path)
                self.assertEqual(
                    (actual, headers["X-Clip-Error"], body), (status, reason, reason.encode())
                )
        logs = self.logs()
        self.assertTrue(any(row.get("clip_error") == "provider_request" for row in logs))
        self.assertTrue(
            any(row.get("code") == "provider_request" and "503" in row["detail"] for row in logs)
        )

    def test_clip_url_matches_the_decoded_cache_path(self):
        track = "/clips/v1/trey/show%20%23%20%26%20100%25.mp3"
        docker("exec", self.container, "cp", SOURCE, "/data/nginx/trey/show # & 100%.mp3")
        for bounds in ["0-5000", "5000-10000"]:
            url = f"{track}/{bounds}.mp3"
            status, headers, _ = self.request(url)
            self.assertEqual((status, headers["X-Clip-Cache"]), (200, "SOURCE"))
            self.assertEqual(self.request(url, "HEAD")[1]["X-Clip-Cache"], "HIT")
        names = docker("exec", self.container, "ls", "/data/nginx/clips/v1/trey/show # & 100%.mp3")
        self.assertEqual(sorted(names.splitlines()), [b"0-5000.mp3", b"5000-10000.mp3"])
        self.assertEqual(self.request(TRACK.replace("trey", "trey/..") + "/0-5000.mp3")[0], 400)


if __name__ == "__main__":
    unittest.main()
