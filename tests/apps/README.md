# Toolkit test apps

Small apps with the same three tasks as the benchmark's web pages, one per toolkit, for reproducing
toolkit quirks (hidden-workspace layout, scrolled-out rows, dropdowns, check buttons).

```
python3 tests/apps/gtk3_app.py form|orders|billing      # PyGObject, GTK 3
python3 tests/apps/gtk4_app.py form|orders|billing      # PyGObject, GTK 4
QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1 python3 tests/apps/qt5_app.py form|orders|billing   # PyQt5
```

- **form:** Full name, Email, Plan dropdown, "I agree" check box, Create account. Success retitles the
  window `SUBMITTED <name>|<email>|<plan>|true` and shows a confirmation code (`K7Q-410` for
  "Priya Raman" on Pro).
- **orders:** 200 rows `Order #4700..4899`, each with a Details button; Details retitles the window
  `OPENED <n>` and shows the status in the row (#4821: "Shipped via UPS, arriving Tuesday").
- **billing:** tabs Profile / Billing / Security; Billing's "Load invoices" fills 12 rows after 1.5 s and
  retitles the window `LOADED` (INV-207 = $91.70).

Launch them on a hidden workspace with focus handed back to the user afterwards: the apps take focus
when they open, even when started "silent" (Hyprland:
`hyprctl dispatch 'hl.dsp.exec_cmd("python3 …", { workspace = "9 silent" })'`, then refocus the
previous window).

Known hard limits (no background route): GTK4 `GtkCheckButton` exposes no AT-SPI action; a Qt5
`QComboBox` never commits a choice made through Selection or Table, only a real click or Enter.
