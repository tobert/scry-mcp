# A small labelled box-and-arrow diagram.
W, H = 520, 160
boxes = [("parse", 20), ("check", 200), ("render", 380)]


def box(label, x):
    return (
        f'<rect x="{x}" y="50" width="120" height="60" rx="10" fill="#eef" stroke="#447"/>'
        f'<text x="{x + 60}" y="86" text-anchor="middle" font-family="sans-serif" '
        f'font-size="18">{label}</text>'
    )


def arrow(x1, x2):
    return f'<line x1="{x1}" y1="80" x2="{x2}" y2="80" stroke="#447" stroke-width="2" marker-end="url(#a)"/>'


parts = [
    f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}">',
    '<defs><marker id="a" markerWidth="10" markerHeight="10" refX="9" refY="5" orient="auto">'
    '<path d="M0,0 L10,5 L0,10 z" fill="#447"/></marker></defs>',
    '<rect width="100%" height="100%" fill="white"/>',
]
parts += [box(label, x) for label, x in boxes]
parts += [arrow(140, 198), arrow(320, 378)]
parts.append("</svg>")
svg("".join(parts))
len(parts)
