"""A GTK window of the tests' own: it writes what happens in it to the file given."""

import json
import os
import sys

import gi

gi.require_version("Gtk", "3.0")
from gi.repository import Gdk, Gtk  # noqa: E402

state = {
    "name": "",
    "password": "",
    "notes": "",
    "count": 0,
    "deleted": 0,
    "escapes": 0,
    "popup": 0,
}
out = sys.argv[1]


def save():
    # Replaced whole, so a test never reads half of it.
    with open(out + ".new", "w", encoding="utf-8") as file:
        json.dump(state, file)
    os.replace(out + ".new", out)


def put(key, value):
    state[key] = value
    save()


def add(key):
    put(key, state[key] + 1)


def on_key(_window, event):
    if event.keyval == Gdk.KEY_Escape:
        add("escapes")
    return False


window = Gtk.Window(title="Wayfinder Test")
window.connect("destroy", Gtk.main_quit)
window.connect("key-press-event", on_key)
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)


def named(widget, name):
    widget.get_accessible().set_name(name)
    box.pack_start(widget, False, False, 0)
    return widget


name = named(Gtk.Entry(), "Name")
name.connect("changed", lambda e: put("name", e.get_text()))
password = named(Gtk.Entry(visibility=False), "Secret")
password.connect("changed", lambda e: put("password", e.get_text()))
named(Gtk.Button(label="Count"), "Count").connect("clicked", lambda _: add("count"))
named(Gtk.Button(label="Delete"), "Delete").connect("clicked", lambda _: add("deleted"))
menu = Gtk.Menu()
item = Gtk.MenuItem(label="Popup item")
item.connect("activate", lambda _: add("popup"))
menu.append(item)
bar = Gtk.MenuBar()
top = Gtk.MenuItem(label="Menu")
top.set_submenu(menu)
bar.append(top)
box.pack_start(bar, False, False, 0)
notes = Gtk.TextView()
notes.get_accessible().set_name("Notes")
scroller = Gtk.ScrolledWindow()
scroller.set_size_request(-1, 120)
scroller.add(notes)
box.pack_start(scroller, False, False, 0)
notes.get_buffer().connect(
    "changed",
    lambda b: put("notes", b.get_text(b.get_start_iter(), b.get_end_iter(), False)),
)
window.add(box)
window.show_all()
save()
Gtk.main()
