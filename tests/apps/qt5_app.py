#!/usr/bin/env python3
"""Qt5 benchmark app: qt5_app.py form|orders|billing"""
import sys
from PyQt5.QtCore import QTimer
from PyQt5.QtWidgets import (QApplication, QCheckBox, QComboBox, QHBoxLayout, QLabel, QLineEdit,
                             QPushButton, QScrollArea, QTabWidget, QVBoxLayout, QWidget)
from common import PLANS, orders, invoices, confirmation

task = sys.argv[1]
app = QApplication(sys.argv[:1])
win = QWidget(); win.setWindowTitle({"form": "Signup", "orders": "Orders", "billing": "Account"}[task]); win.resize(900, 700)
root = QVBoxLayout(win)

if task == "form":
    root.addWidget(QLabel("Create account"))
    def row(label, widget):
        h = QHBoxLayout(); l = QLabel(label); l.setBuddy(widget); widget.setAccessibleName(label)
        h.addWidget(l); h.addWidget(widget); root.addLayout(h)
    name, email, plan = QLineEdit(), QLineEdit(), QComboBox(); plan.addItems(PLANS)
    row("Full name", name); row("Email", email); row("Plan", plan)
    agree = QCheckBox("I agree to the terms"); root.addWidget(agree)
    btn = QPushButton("Create account"); root.addWidget(btn)
    msg = QLabel(""); root.addWidget(msg); root.addStretch()
    def submit():
        n, m, p, a = name.text().strip(), email.text().strip(), plan.currentText(), agree.isChecked()
        if not n or not m or p == PLANS[0] or not a:
            msg.setText("Please fill in every field and accept the terms."); return
        msg.setText(confirmation(n, p)); win.setWindowTitle(f"SUBMITTED {n}|{m}|{p}|true")
    btn.clicked.connect(submit)
elif task == "orders":
    root.addWidget(QLabel("Your orders"))
    area = QScrollArea(); area.setWidgetResizable(True); inner = QWidget(); v = QVBoxLayout(inner)
    for i, total, st in orders():
        h = QHBoxLayout(); h.addWidget(QLabel(f"Order #{i}")); h.addWidget(QLabel(total))
        status = QLabel(""); d = QPushButton("Details"); d.setAccessibleName("Details")
        d.clicked.connect(lambda _c=False, i=i, st=st, status=status: (status.setText(st), win.setWindowTitle(f"OPENED {i}")))
        h.addWidget(d); h.addWidget(status); h.addStretch(); v.addLayout(h)
    area.setWidget(inner); root.addWidget(area)
else:
    root.addWidget(QLabel("Account settings"))
    tabs = QTabWidget(); root.addWidget(tabs)
    tabs.addTab(QLabel("Name: Sam Example"), "Profile")
    bill = QWidget(); bv = QVBoxLayout(bill); bv.addWidget(QLabel("Invoices are archived."))
    load = QPushButton("Load invoices"); bv.addWidget(load); inv = QVBoxLayout(); bv.addLayout(inv); bv.addStretch()
    tabs.addTab(bill, "Billing"); tabs.addTab(QLabel("Two-factor authentication is on."), "Security")
    def clear():
        while inv.count():
            w = inv.takeAt(0).widget()
            if w: w.deleteLater()
    def fill():
        clear()
        for line in invoices(): inv.addWidget(QLabel(line))
        win.setWindowTitle("LOADED")
    def on_load():
        clear(); inv.addWidget(QLabel("Loading…")); QTimer.singleShot(1500, fill)
    load.clicked.connect(on_load)

win.show()
sys.exit(app.exec_())
