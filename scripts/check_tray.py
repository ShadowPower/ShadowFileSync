"""Run with dbus-next in an isolated dbus-run-session and 1440x900 Xvfb."""
import argparse
import asyncio
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory

from dbus_next import Variant
from dbus_next.aio import MessageBus
from dbus_next.service import ServiceInterface, method, dbus_property
from dbus_next.constants import PropertyAccess

WATCHER = "org.kde.StatusNotifierWatcher"


class Host(ServiceInterface):
    def __init__(self):
        super().__init__(WATCHER)
        self.items = asyncio.Queue()

    @dbus_property(access=PropertyAccess.READ)
    def IsStatusNotifierHostRegistered(self) -> "b":
        return True

    @method()
    def RegisterStatusNotifierItem(self, service: "s"):
        self.items.put_nowait(service)


async def test(binary, base):
    bus = await MessageBus().connect()
    host = Host()
    bus.export("/StatusNotifierWatcher", host)
    await bus.request_name(WATCHER)
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    settings = base / "shadowfilesync" / "tasks.json"
    settings.parent.mkdir()
    settings.write_text(json.dumps({"jobs": [{
        "name": "TrayTest", "monitor": {"delay": 1},
        "pairs": [{"left": str(left), "right": str(right)}],
    }]}))
    env = dict(os.environ, HOME=str(base), XDG_DATA_HOME=str(base),
               XDG_SESSION_TYPE="x11", WINIT_X11_SCALE_FACTOR="1")
    for key in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
        env.pop(key, None)
    child = subprocess.Popen([binary], env=env)

    def xdo(*args):
        return subprocess.check_output(["xdotool", *map(str, args)], timeout=10)

    async def click(x, y):
        xdo("mousemove", "--window", window, x, y, "click", 1)
        await asyncio.sleep(.6)

    async def interface(service, path, name):
        intro = await bus.introspect(service, path)
        return bus.get_proxy_object(service, path, intro).get_interface(name)

    def visible():
        return subprocess.run(["xdotool","search","--onlyvisible","--pid",str(child.pid),"--name","ShadowFileSync"],capture_output=True).returncode == 0

    async def hide():
        await click(990, 34)
        service = await asyncio.wait_for(host.items.get(), 5)
        await asyncio.sleep(.6)
        assert not visible()
        return await interface(service, "/StatusNotifierItem", "org.kde.StatusNotifierItem")

    try:
        window = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid,
                     "--name", "ShadowFileSync").splitlines()[-1].decode()
        await asyncio.sleep(1)
        xdo("windowfocus", window)
        await click(80, 590)
        await click(1150, 745)
        item = await hide()
        assert "TrayTest" in await item.get_title()
        menu = await interface(item.bus_name, "/MenuBar", "com.canonical.dbusmenu")

        async def toggle(label):
            _, layout = await menu.call_get_layout(0, -1, ["label"])
            entry = next(x.value for x in layout[2] if x.value[1]["label"].value == label)
            await menu.call_event(entry[0], "clicked", Variant("i", 0), 0)
            await asyncio.sleep(1)

        await toggle("暂停")
        assert "已暂停" in await item.get_title()
        await toggle("继续")
        for i in range(1, 4):
            (left / f"file{i}").write_text("content")
            for _ in range(30):
                await asyncio.sleep(.2)
                if f" {i} 项" in await item.get_title():
                    break
            else:
                raise AssertionError(await item.get_title())
        await item.call_activate(0, 0)
        await asyncio.sleep(1)
        assert visible()
        await hide()
        await bus.release_name(WATCHER)
        await asyncio.sleep(1)
        assert visible()
        await click(990, 34)
        assert visible()
        print("Passed: tray registration, pause/resume, three hidden passes, restore and lost host")
    finally:
        child.terminate()
        child.wait(timeout=8)
        bus.disconnect()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
    with TemporaryDirectory() as tmp:
        asyncio.run(test(parser.parse_args().bin.absolute(), Path(tmp)))
