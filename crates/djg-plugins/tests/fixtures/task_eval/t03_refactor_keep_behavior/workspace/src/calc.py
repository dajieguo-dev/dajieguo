def total_with_tax(items, rate):
    subtotal = 0
    for item in items:
        subtotal += item["price"] * item["qty"]
    return round(subtotal * (1 + rate), 2)


def format_receipt(items, rate):
    return f"TOTAL={total_with_tax(items, rate):.2f}"
