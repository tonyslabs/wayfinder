"""A window with a cookie notice over an app, for the task tests. It writes what was clicked to
the file given; with "ticking" its title changes by itself."""

import json
import os
import sys

import gi

gi.require_version("Gtk", "3.0")
from gi.repository import GLib, Gtk  # noqa: E402

state = {"accept": 0, "reject": 0, "search": 0}
out = sys.argv[1]


def save():
    with open(out + ".new", "w", encoding="utf-8") as file:
        json.dump(state, file)
    os.replace(out + ".new", out)


window = Gtk.Window(title="Cookies Test")
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
window.add(box)
banner = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)


def gone(_button, key):
    state[key] += 1
    save()
    banner.destroy()


def search(_button):
    state["search"] += 1
    save()


def tick(count=[0]):
    count[0] += 1
    window.set_title(f"Cookies Test {count[0]}")
    return True


for label, key in (("Accept all", "accept"), ("Reject", "reject")):
    button = Gtk.Button(label=label)
    button.connect("clicked", gone, key)
    banner.pack_start(button, False, False, 0)
for label in ("Search", "Home", "About"):
    button = Gtk.Button(label=label)
    button.connect("clicked", search)
    box.pack_start(button, False, False, 0)
box.pack_start(banner, False, False, 0)
window.show_all()
save()
if "ticking" in sys.argv:
    GLib.timeout_add(1000, tick)
Gtk.main()
