import asyncio
import io
import json
import struct
import zipfile

import httpx
import pytest

from starfold import (
    AsyncStarfold,
    AuthError,
    ForbiddenError,
    NotFoundError,
    ReadOnlyError,
    Recording,
    RecordingOffError,
    Screenshot,
    Segments,
    Starfold,
    StarfoldConnectionError,
    StarfoldError,
    StarfoldTimeoutError,
    act,
)

RID = "5f0c2a9e41b7d36c8e0f1a2b3c4d5e6f"
PNG = b"\x89PNG\r\n\x1a\n" + b"\x00\x00\x00\rIHDR" + struct.pack(">II", 1280, 800) + b"\x08\x02\x00\x00\x00"


class Server:
    """Answers like the starfold server and keeps the requests it saw."""

    def __init__(self, password: str = "pw") -> None:
        self.password = password
        self.seen: list[httpx.Request] = []
        self.read_only = False
        self.segments = [b"mp4"]
        self.end_reason = "stopped"
        self.content_type = "application/zip"
        self.seq_header = "x-starfold-seq"
        self.recording_on = True

    def recording(self, *parts: bytes) -> httpx.Response:
        names = [f"segment-{i + 1}.mp4" for i in range(len(parts))]
        manifest = {
            "end_reason": self.end_reason,
            "segments": [{"file": n, "start_ms": 0, "duration_ms": 1, "frames": 1} for n in names],
        }
        out = io.BytesIO()
        with zipfile.ZipFile(out, "w") as z:
            z.writestr("manifest.json", json.dumps(manifest))
            for n, p in zip(names, parts, strict=True):
                z.writestr(n, p)
        return httpx.Response(200, content=out.getvalue(), headers={"content-type": self.content_type})

    def __call__(self, req: httpx.Request) -> httpx.Response:
        self.seen.append(req)
        if req.headers.get("authorization") != f"Bearer {self.password}":
            return httpx.Response(401, text="starfold needs its password")
        path, q = req.url.path, req.url.params
        if path == "/screenshot":
            return httpx.Response(200, content=PNG, headers={self.seq_header: "41"})
        if path == "/wait":
            return httpx.Response(200, json={"changed": "since" in q, "timed_out": False, "seq": 42, "waited_ms": 7})
        if path == "/input":
            if self.read_only:
                return httpx.Response(
                    403, json={"error": "this server is read-only (--read-only): input is refused", "read_only": True}
                )
            return httpx.Response(200, json={"seq": 40, "events": len(json.loads(req.content))})
        if path.startswith("/record") and not self.recording_on:
            return httpx.Response(
                403,
                json={"error": "recording is off (start the server with --enable-recording)", "recording": False},
            )
        if path == "/record":
            assert q["format"] == "zip"
            return self.recording(b"mp4:" + q["seconds"].encode())
        if path == "/record/start":
            return httpx.Response(200, json={"id": RID, "max_seconds": 300})
        if path == "/record/stop":
            if q["id"] != RID:
                return httpx.Response(404, json={"error": "no such recording"})
            assert q["format"] == "zip"
            return self.recording(*self.segments)
        if path == "/files/list":
            entries = [{"name": "a.txt", "dir": False, "size": 3, "mtime": 1700000000000}]
            return httpx.Response(200, json={"path": q["path"], "entries": entries})
        if path == "/files/download":
            return httpx.Response(403, json={"error": "downloads are disabled"})
        if path == "/files/upload":
            assert req.headers["x-starfold-upload"] == "1"
            assert req.headers["x-voxl-upload"] == "1"
            return httpx.Response(200, json={"path": f"Downloads/{q['name']}", "size": len(req.content)})
        return httpx.Response(404, json={"error": "not found"})

    def last_json(self):
        return json.loads(self.seen[-1].content)


@pytest.fixture
def server():
    return Server()


@pytest.fixture
def sf(server):
    with Starfold("http://desk:6901", password="pw", transport=httpx.MockTransport(server)) as c:
        yield c


def test_screenshot(sf):
    shot = sf.screenshot()
    assert shot.png == PNG
    assert shot.seq == 41
    assert shot.size == (1280, 800)


def test_screenshot_save(sf, tmp_path):
    assert sf.screenshot().save(tmp_path / "s.png").read_bytes() == PNG


def test_screenshot_image():
    pil = pytest.importorskip("PIL.Image")
    out = io.BytesIO()
    pil.new("RGB", (3, 2), (10, 20, 30)).save(out, "PNG")
    image = Screenshot(png=out.getvalue(), seq=1).image()
    assert (image.format, image.mode, image.size) == ("PNG", "RGB", (3, 2))
    assert image.getpixel((2, 1)) == (10, 20, 30)


@pytest.mark.parametrize("fmt", ["GIF", "JPEG", "TIFF"])
def test_screenshot_image_opens_only_png(fmt):
    pil = pytest.importorskip("PIL.Image")
    out = io.BytesIO()
    pil.new("RGB", (3, 2)).save(out, fmt)
    with pytest.raises(OSError, match="cannot identify image file"):
        Screenshot(png=out.getvalue(), seq=1).image()


def test_wait_params_and_result(sf, server):
    r = sf.wait(change=True, since=41, region=(0, 0, 800, 600), timeout_ms=2000)
    assert (r.changed, r.timed_out, r.seq, r.waited_ms) == (True, False, 42, 7)
    q = server.seen[-1].url.params
    assert dict(q) == {"change": "1", "since": "41", "region": "0,0,800,600", "timeout": "2000"}
    sf.wait(idle_ms=500)
    assert dict(server.seen[-1].url.params) == {"idle": "500"}


def test_wait_gets_its_timeout_on_top(sf, server):
    sf.wait(timeout_ms=60_000)
    assert server.seen[-1].extensions["timeout"]["read"] == 90.0


def test_input_methods_send_actions(sf, server):
    r = sf.click(10, 20)
    assert (r.seq, r.events) == (40, 1)
    assert server.last_json() == [{"type": "click", "button": "left", "count": 1, "x": 10, "y": 20}]
    sf.double_click(button="right")
    assert server.last_json() == [{"type": "click", "button": "right", "count": 2}]
    sf.move(1, 2)
    assert server.last_json() == [{"type": "move", "x": 1, "y": 2}]
    sf.scroll(dy=3)
    assert server.last_json() == [{"type": "scroll", "dx": 0, "dy": 3}]
    sf.key("ctrl+c")
    assert server.last_json() == [{"type": "key", "key": "ctrl+c"}]
    sf.type_text("hi\n")
    assert server.last_json() == [{"type": "type", "text": "hi\n"}]
    sf.mouse_down(5, 5)
    assert server.last_json() == [{"type": "down", "button": "left", "x": 5, "y": 5}]
    sf.mouse_up()
    assert server.last_json() == [{"type": "up", "button": "left"}]
    assert server.seen[-1].headers["content-type"] == "application/json"


def test_drag_moves_in_steps(sf, server):
    sf.drag(0, 0, 100, 50, steps=2, step_ms=5)
    assert server.last_json() == [
        {"type": "down", "button": "left", "x": 0, "y": 0},
        {"type": "pause", "ms": 5},
        {"type": "move", "x": 50, "y": 25},
        {"type": "pause", "ms": 5},
        {"type": "move", "x": 100, "y": 50},
        {"type": "up", "button": "left"},
    ]


def test_actions_batch_flattens_and_extends_timeout(sf, server):
    sf.actions([act.key("ctrl+l"), act.pause(20_000), act.drag(0, 0, 1, 1, steps=1), act.type_text("x")])
    body = server.last_json()
    assert [a["type"] for a in body] == ["key", "pause", "down", "pause", "move", "up", "type"]
    assert server.seen[-1].extensions["timeout"]["read"] == pytest.approx(30 + 20.01 + 0.01)


def test_half_a_position_is_refused():
    with pytest.raises(ValueError):
        act.click(x=1)


def test_read_only(sf, server):
    server.read_only = True
    with pytest.raises(ReadOnlyError) as e:
        sf.key("Enter")
    assert e.value.status == 403
    assert "read-only" in e.value.message


def test_wrong_password():
    with (
        Starfold("http://desk:6901", password="nope", transport=httpx.MockTransport(Server())) as c,
        pytest.raises(AuthError),
    ):
        c.screenshot()


def test_password_from_environment(monkeypatch):
    monkeypatch.delenv("VOXL_PASSWORD", raising=False)
    monkeypatch.setenv("STARFOLD_PASSWORD", "pw")
    with Starfold("http://desk:6901", transport=httpx.MockTransport(Server())) as c:
        assert c.screenshot().seq == 41


def test_voxl_password_still_works_and_warns(monkeypatch):
    monkeypatch.delenv("STARFOLD_PASSWORD", raising=False)
    monkeypatch.setenv("VOXL_PASSWORD", "pw")
    with pytest.warns(DeprecationWarning, match="VOXL_PASSWORD is deprecated: use STARFOLD_PASSWORD"):
        c = Starfold("http://desk:6901", transport=httpx.MockTransport(Server()))
    with c:
        assert c.screenshot().seq == 41


def test_starfold_password_wins_over_voxl_password(monkeypatch):
    monkeypatch.setenv("STARFOLD_PASSWORD", "pw")
    monkeypatch.setenv("VOXL_PASSWORD", "old")
    with pytest.warns(DeprecationWarning, match="VOXL_PASSWORD is ignored: STARFOLD_PASSWORD is set"):
        c = Starfold("http://desk:6901", transport=httpx.MockTransport(Server()))
    with c:
        assert c.screenshot().seq == 41


def test_seq_from_a_server_that_only_sends_the_voxl_header(sf, server):
    server.seq_header = "x-voxl-seq"
    assert sf.screenshot().seq == 41


def test_recording(sf, server):
    assert sf.record(2.5) == [b"mp4:2.5"]
    assert server.seen[-1].extensions["timeout"]["read"] == 32.5
    rec = sf.record_start()
    assert rec == Recording(id=RID, max_seconds=300)
    clips = sf.record_stop(rec)
    assert clips == [b"mp4"]
    assert clips.end_reason == "stopped"
    assert sf.record_stop(RID) == [b"mp4"]
    with pytest.raises(NotFoundError):
        sf.record_stop("0" * 32)


def test_a_number_is_not_a_recording_id_and_is_never_sent(sf, server):
    sent = len(server.seen)
    for wrong in (3, 3.0, None, Recording(id=3, max_seconds=300)):  # type: ignore[arg-type]
        with pytest.raises(TypeError, match="a recording id is a string"):
            sf.record_stop(wrong)  # type: ignore[arg-type]
    assert len(server.seen) == sent


def test_a_server_that_does_not_record_says_so(sf, server):
    server.recording_on = False
    for call in (lambda: sf.record(1), sf.record_start, lambda: sf.record_stop(RID)):
        with pytest.raises(RecordingOffError, match="--enable-recording") as e:
            call()
        assert isinstance(e.value, ForbiddenError)
        assert e.value.status == 403


def test_recording_with_several_segments(sf, server):
    server.segments = [b"part1", b"part2", b"part3"]
    server.end_reason = "segment_cap"
    clips = sf.record_stop(RID)
    assert isinstance(clips, Segments)
    assert clips == [b"part1", b"part2", b"part3"]
    assert clips.end_reason == "segment_cap"


def test_the_zip_media_type_is_case_insensitive(sf, server):
    server.content_type = "Application/Zip; charset=binary"
    assert sf.record_stop(RID) == [b"mp4"]


def test_a_server_without_segments_answers_with_one_mp4():
    def older(req: httpx.Request) -> httpx.Response:
        return httpx.Response(200, content=b"mp4", headers={"content-type": "video/mp4"})

    with Starfold("http://desk:6901", password="pw", transport=httpx.MockTransport(older)) as c:
        clips = c.record_stop(RID)
    assert clips == [b"mp4"]
    assert clips.end_reason is None


def test_files(sf, server, tmp_path):
    listing = sf.files_list("Documents")
    assert listing.path == "Documents"
    assert [(e.name, e.dir, e.size, e.mtime_ms) for e in listing.entries] == [("a.txt", False, 3, 1700000000000)]
    with pytest.raises(ForbiddenError) as e:
        sf.files_download("a.txt")
    assert not isinstance(e.value, ReadOnlyError)
    local = tmp_path / "up.bin"
    local.write_bytes(b"12345")
    up = sf.files_upload("up.bin", local, sub="x")
    assert (up.path, up.size) == ("Downloads/up.bin", 5)
    assert dict(server.seen[-1].url.params) == {"name": "up.bin", "sub": "x"}
    assert sf.files_upload("b.bin", b"ab", path="Desktop").size == 2


def test_other_errors_keep_status():
    def handler(req):
        return httpx.Response(400, json={"error": "region is off screen"})

    with Starfold(password="pw", transport=httpx.MockTransport(handler)) as c, pytest.raises(StarfoldError) as e:
        c.wait(region=(9999, 0, 1, 1))
    assert e.value.status == 400
    assert "off screen" in str(e.value)


def test_transport_errors_are_wrapped():
    def timeout(req):
        raise httpx.ReadTimeout("slow", request=req)

    def refused(req):
        raise httpx.ConnectError("refused", request=req)

    with Starfold(transport=httpx.MockTransport(timeout)) as c, pytest.raises(StarfoldTimeoutError):
        c.screenshot()
    with Starfold(transport=httpx.MockTransport(refused)) as c, pytest.raises(StarfoldConnectionError):
        c.screenshot()


def test_other_403s_on_input_are_not_read_only():
    def handler(req):
        return httpx.Response(403, text="host read-only.example is not allowed (--allowed-hosts)")

    with Starfold(transport=httpx.MockTransport(handler)) as c, pytest.raises(ForbiddenError) as e:
        c.click()
    assert not isinstance(e.value, ReadOnlyError)


def test_url_prefix_is_kept():
    paths = []

    def handler(req):
        paths.append(req.url.path)
        return httpx.Response(
            403, json={"error": "this server is read-only (--read-only): input is refused", "read_only": True}
        )

    with Starfold("http://proxy/desk/", transport=httpx.MockTransport(handler)) as c, pytest.raises(ReadOnlyError):
        c.key("a")
    assert paths == ["/desk/input"]


def test_async_client(server):
    async def run():
        async with AsyncStarfold("http://desk:6901", password="pw", transport=httpx.MockTransport(server)) as c:
            shot = await c.screenshot()
            r = await c.type_text("ok")
            w = await c.wait(change=True, since=r.seq)
            server.read_only = True
            with pytest.raises(ReadOnlyError):
                await c.click()
            return shot, r, w

    shot, r, w = asyncio.run(run())
    assert shot.seq == 41
    assert r.seq == 40
    assert w.changed
