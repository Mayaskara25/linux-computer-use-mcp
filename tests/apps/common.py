"""Data shared by the benchmark's toolkit apps (same tasks and answers as the web pages)."""
import random

PLANS = ["Choose…", "Basic", "Pro", "Team"]


def orders():
    random.seed(7)
    carriers = ["DHL", "UPS", "FedEx", "USPS"]
    out = []
    for i in range(4700, 4900):
        st = random.choice(["Shipped via " + random.choice(carriers), "Processing", "Delivered", "Cancelled"])
        if i == 4821:
            st = "Shipped via UPS, arriving Tuesday"
        out.append((i, f"${(i * 7) % 300 + 20}.00", st))
    return out


def invoices():
    return [f"INV-{i}: ${(i * 13) % 90 + 10}.{i % 10}0" for i in range(201, 213)]


def confirmation(name, plan):
    return f"Account created for {name}. Confirmation code: K7Q-{len(name) * 37 + len(plan)}"
