#!/usr/bin/env python3
"""GTK4 benchmark app: gtk4_app.py form|orders|billing"""
import sys
import gi
gi.require_version("Gtk", "4.0")
from gi.repository import Gtk, GLib
from common import PLANS, orders, invoices, confirmation

task = sys.argv[1]


def build(app):
    win = Gtk.ApplicationWindow(application=app, title={"form": "Signup", "orders": "Orders", "billing": "Account"}[task])
    win.set_default_size(900, 700)
    root = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
    for side in ("top", "bottom", "start", "end"): getattr(root, f"set_margin_{side}")(20)
    win.set_child(root)
    if task == "form":
        root.append(Gtk.Label(label="Create account"))
        def row(label, widget):
            b = Gtk.Box(spacing=8); l = Gtk.Label(label=label, xalign=0); l.set_mnemonic_widget(widget)
            widget.update_property([Gtk.AccessibleProperty.LABEL], [label])
            widget.set_hexpand(True); b.append(l); b.append(widget); root.append(b)
        name, email = Gtk.Entry(), Gtk.Entry()
        plan = Gtk.DropDown.new_from_strings(PLANS)
        row("Full name", name); row("Email", email); row("Plan", plan)
        agree = Gtk.CheckButton(label="I agree to the terms"); root.append(agree)
        btn = Gtk.Button(label="Create account"); root.append(btn)
        msg = Gtk.Label(label=""); root.append(msg)
        def submit(_):
            n, m, a = name.get_text().strip(), email.get_text().strip(), agree.get_active()
            p = PLANS[plan.get_selected()] if plan.get_selected() < len(PLANS) else None
            if not n or not m or p in (None, PLANS[0]) or not a:
                msg.set_text("Please fill in every field and accept the terms."); return
            msg.set_text(confirmation(n, p)); win.set_title(f"SUBMITTED {n}|{m}|{p}|true")
        btn.connect("clicked", submit)
    elif task == "orders":
        root.append(Gtk.Label(label="Your orders"))
        sw = Gtk.ScrolledWindow(); sw.set_vexpand(True); lb = Gtk.ListBox(); sw.set_child(lb); root.append(sw)
        for i, total, st in orders():
            b = Gtk.Box(spacing=16)
            b.append(Gtk.Label(label=f"Order #{i}")); b.append(Gtk.Label(label=total))
            status = Gtk.Label(label=""); d = Gtk.Button(label="Details")
            d.connect("clicked", lambda _b, i=i, st=st, status=status: (status.set_text(st), win.set_title(f"OPENED {i}")))
            b.append(d); b.append(status); lb.append(b)
    else:
        root.append(Gtk.Label(label="Account settings"))
        nb = Gtk.Notebook(); nb.set_vexpand(True); root.append(nb)
        nb.append_page(Gtk.Label(label="Name: Sam Example"), Gtk.Label(label="Profile"))
        bill = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
        bill.append(Gtk.Label(label="Invoices are archived."))
        load = Gtk.Button(label="Load invoices"); bill.append(load)
        inv = Gtk.Box(orientation=Gtk.Orientation.VERTICAL); bill.append(inv)
        nb.append_page(bill, Gtk.Label(label="Billing"))
        nb.append_page(Gtk.Label(label="Two-factor authentication is on."), Gtk.Label(label="Security"))
        def clear():
            while (c := inv.get_first_child()) is not None: inv.remove(c)
        def fill():
            clear()
            for line in invoices(): inv.append(Gtk.Label(label=line, xalign=0))
            win.set_title("LOADED"); return False
        def on_load(_):
            clear(); inv.append(Gtk.Label(label="Loading…")); GLib.timeout_add(1500, fill)
        load.connect("clicked", on_load)
    win.present()


app = Gtk.Application(application_id=f"dev.mcptest.gtk4{task}")
app.connect("activate", build)
app.run([])
