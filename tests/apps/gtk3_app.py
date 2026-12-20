#!/usr/bin/env python3
"""GTK3 benchmark app: gtk3_app.py form|orders|billing"""
import sys
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, GLib
from common import PLANS, orders, invoices, confirmation

task = sys.argv[1]
win = Gtk.Window(title={"form": "Signup", "orders": "Orders", "billing": "Account"}[task])
win.set_default_size(900, 700)
win.connect("destroy", Gtk.main_quit)
root = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8, margin=20)
win.add(root)

if task == "form":
    root.pack_start(Gtk.Label(label="Create account"), False, False, 0)
    def row(label, widget):
        b = Gtk.Box(spacing=8); l = Gtk.Label(label=label, xalign=0); l.set_mnemonic_widget(widget)
        b.pack_start(l, False, False, 0); b.pack_start(widget, True, True, 0); root.pack_start(b, False, False, 0)
    name, email = Gtk.Entry(), Gtk.Entry()
    plan = Gtk.ComboBoxText()
    for p in PLANS: plan.append_text(p)
    plan.set_active(0)
    row("Full name", name); row("Email", email); row("Plan", plan)
    agree = Gtk.CheckButton(label="I agree to the terms"); root.pack_start(agree, False, False, 0)
    btn = Gtk.Button(label="Create account"); root.pack_start(btn, False, False, 0)
    msg = Gtk.Label(label=""); root.pack_start(msg, False, False, 0)
    def submit(_):
        n, m, p, a = name.get_text().strip(), email.get_text().strip(), plan.get_active_text(), agree.get_active()
        if not n or not m or p in (None, PLANS[0]) or not a:
            msg.set_text("Please fill in every field and accept the terms."); return
        msg.set_text(confirmation(n, p)); win.set_title(f"SUBMITTED {n}|{m}|{p}|true")
    btn.connect("clicked", submit)
elif task == "orders":
    root.pack_start(Gtk.Label(label="Your orders"), False, False, 0)
    sw = Gtk.ScrolledWindow(); sw.set_vexpand(True); lb = Gtk.ListBox(); sw.add(lb); root.pack_start(sw, True, True, 0)
    for i, total, st in orders():
        b = Gtk.Box(spacing=16, margin=4)
        b.pack_start(Gtk.Label(label=f"Order #{i}"), False, False, 0); b.pack_start(Gtk.Label(label=total), False, False, 0)
        status = Gtk.Label(label=""); d = Gtk.Button(label="Details")
        d.connect("clicked", lambda _b, i=i, st=st, status=status: (status.set_text(st), win.set_title(f"OPENED {i}")))
        b.pack_start(d, False, False, 0); b.pack_start(status, False, False, 0); lb.add(b)
else:
    root.pack_start(Gtk.Label(label="Account settings"), False, False, 0)
    nb = Gtk.Notebook(); root.pack_start(nb, True, True, 0)
    nb.append_page(Gtk.Label(label="Name: Sam Example"), Gtk.Label(label="Profile"))
    bill = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
    bill.pack_start(Gtk.Label(label="Invoices are archived."), False, False, 0)
    load = Gtk.Button(label="Load invoices"); bill.pack_start(load, False, False, 0)
    inv = Gtk.Box(orientation=Gtk.Orientation.VERTICAL); bill.pack_start(inv, False, False, 0)
    nb.append_page(bill, Gtk.Label(label="Billing"))
    nb.append_page(Gtk.Label(label="Two-factor authentication is on."), Gtk.Label(label="Security"))
    def fill():
        for c in inv.get_children(): inv.remove(c)
        for line in invoices(): inv.pack_start(Gtk.Label(label=line, xalign=0), False, False, 0)
        inv.show_all(); win.set_title("LOADED"); return False
    def on_load(_):
        for c in inv.get_children(): inv.remove(c)
        inv.pack_start(Gtk.Label(label="Loading…"), False, False, 0); inv.show_all(); GLib.timeout_add(1500, fill)
    load.connect("clicked", on_load)

win.show_all()
Gtk.main()
