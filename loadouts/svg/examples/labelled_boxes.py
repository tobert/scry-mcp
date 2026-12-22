# A labelled box-and-arrow diagram whose boxes are sized to their labels.
labels = ["parse", "check the markup", "render"]
SIZE, PAD, GAP, TOP, H = 18, 16, 60, 50, 60


def box(label, x):
    """The box's markup and its right edge."""
    w, h, ascent = scry.measure(label, SIZE)
    width = w + 2 * PAD
    baseline = TOP + (H - h) / 2 + ascent
    return (
        f'<rect x="{x}" y="{TOP}" width="{width}" height="{H}" rx="10" fill="#eef" stroke="#447"/>'
        f'<text x="{x + PAD}" y="{baseline}">{label}</text>'
    ), x + width


def arrow(x1, x2):
    y = TOP + H / 2
    return f'<line x1="{x1}" y1="{y}" x2="{x2}" y2="{y}" stroke="#447" stroke-width="2" marker-end="url(#a)"/>'


parts, x = [], 20
for i, label in enumerate(labels):
    markup, right = box(label, x)
    parts.append(markup)
    x = right + GAP
    if i < len(labels) - 1:
        parts.append(arrow(right, x - 2))
W = right + 20

svg(
    f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="160" '
    f'font-family="sans-serif" font-size="{SIZE}">'
    '<defs><marker id="a" markerWidth="10" markerHeight="10" refX="9" refY="5" orient="auto">'
    '<path d="M0,0 L10,5 L0,10 z" fill="#447"/></marker></defs>'
    '<rect width="100%" height="100%" fill="white"/>' + "".join(parts) + "</svg>"
)
W
