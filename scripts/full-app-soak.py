"""Linux only. Run the ignored Rust GUI test against four local synthetic cameras."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import gi

gi.require_version("Gst", "1.0")
gi.require_version("GstRtspServer", "1.0")
from gi.repository import GLib, Gst, GstRtspServer


class Recorder(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def respond(self):
        self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if self.path.endswith("/Login") and not self.headers.get("Authorization"):
            self.send_response(401)
            self.send_header("WWW-Authenticate", 'Digest realm="test", nonce="12345"')
            self.end_headers()
            return
        data = {}
        if "/LiveStreamURL" in self.path:
            channel = int(self.path.split("/Channels/")[1].split("/")[0])
            data = {"URL": f"rtsp://127.0.0.1:{self.server.rtsp_port}/camera{channel}"}
        elif self.path.endswith("/DeviceInfo"):
            data = dict(DeviceName="Fixture", DeviceModel="Test", SerialNumber="Test", FirmwareVersion="1")
        body = {"Response": {"StatusCode": 0, "Data": data}}
        if self.path == "/cgi-bin/main-cgi":
            body = {"DetailChList": [
                dict(stResourceCode=f"{i:04x}", szResourceName=f"Camera {i}", u8bIsOnline=1, u8StreamNum=2)
                for i in range(1, 5)]}
        payload = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    do_GET = do_POST = do_PUT = respond


def run(seconds):
    artifacts = subprocess.check_output([
        "cargo", "test", "--locked", "-p", "alibivms", "--no-run", "--message-format=json"
    ], text=True)
    binary = next(msg["executable"] for msg in map(json.loads, artifacts.splitlines())
                  if msg.get("executable") and msg["target"]["name"] == "alibivms")
    Gst.init(None)
    rtsp = GstRtspServer.RTSPServer.new()
    rtsp.set_address("127.0.0.1")
    rtsp.set_service("0")
    for i, pattern in enumerate(("ball", "smpte", "zone-plate", "blink"), 1):
        factory = GstRtspServer.RTSPMediaFactory.new()
        factory.set_launch(f"( videotestsrc is-live=true pattern={pattern} ! "
                           "video/x-raw,format=I420,width=320,height=192,framerate=10/1 ! "
                           "jpegenc ! rtpjpegpay name=pay0 pt=26 )")
        rtsp.get_mount_points().add_factory(f"/camera{i}", factory)
    if not rtsp.attach(None):
        raise RuntimeError("Could not start the local RTSP fixture")
    loop = GLib.MainLoop()
    threading.Thread(target=loop.run, daemon=True).start()
    with ThreadingHTTPServer(("127.0.0.1", 0), Recorder) as server, tempfile.TemporaryDirectory() as tmp:
        server.rtsp_port = rtsp.get_bound_port()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        root = Path(tmp)
        profile = root / "config/alibivms"
        profile.mkdir(parents=True)
        config = dict(check_updates=False, thumbnails=False, layout=4,
                      sites=[dict(id="fixture", name="Test recorder", username="test", password="",
                                  nvr_url=f"http://127.0.0.1:{server.server_port}")],
                      live=[dict(site="fixture", channel=i, main=False) for i in range(1, 5)])
        (profile / "config.json").write_text(json.dumps(config))
        env = dict(os.environ, HOME=tmp, XDG_CONFIG_HOME=str(root / "config"), XDG_DATA_HOME=str(root / "data"),
                   XDG_CACHE_HOME=str(root / "cache"), ALIBI_TEST_PROFILE=tmp, ALIBI_TEST_SECONDS=str(seconds),
                   NO_PROXY="127.0.0.1,localhost", no_proxy="127.0.0.1,localhost", GTK_A11Y="none")
        env.pop("ALIBI_SCREENSHOT", None)
        try:
            subprocess.run([binary, "full_application_soak", "--ignored", "--nocapture", "--test-threads=1"],
                           env=env, check=True, timeout=seconds + 90)
            if not list((profile / "backups").glob("config-*.bak")):
                raise RuntimeError("Launch did not create the daily backup")
        finally:
            server.shutdown()
            loop.quit()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seconds", type=int, default=86400)
    args = parser.parse_args()
    if args.seconds < 5:
        parser.error("use at least 5 seconds")
    run(args.seconds)
