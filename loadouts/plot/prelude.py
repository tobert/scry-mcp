# The plot loadout's prelude: matplotlib figures become cell output, like
# Jupyter's inline backend. Runs once in each new notebook, before its
# first cell, with the same import rules as a cell.
import io as _scry_io

import matplotlib.figure as _scry_mpl_figure


def _scry_figure_bundle(fig):
    """A figure as SVG and PNG, cropped to what was drawn."""
    as_svg = _scry_io.StringIO()
    fig.savefig(as_svg, format="svg", bbox_inches="tight")
    as_png = _scry_io.BytesIO()
    fig.savefig(as_png, format="png", dpi=100, bbox_inches="tight")
    return {"image/svg+xml": as_svg.getvalue(), "image/png": as_png.getvalue()}


scry.register_formatter(_scry_mpl_figure.Figure, _scry_figure_bundle)


def _scry_show_figures(*args, **kwargs):
    """Display every open figure that hasn't been displayed, then close them all."""
    for num in plt.get_fignums():
        fig = plt.figure(num)
        if not scry.displayed(fig):
            display(fig)
    plt.close("all")


# plt.show() displays now; whatever is still open when a cell ends is
# displayed then.
plt.show = _scry_show_figures
__scry_post_cell__ = _scry_show_figures
