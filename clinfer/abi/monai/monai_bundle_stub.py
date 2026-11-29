"""Stand-in for the MONAI Bundle: a model-free spleen-shaped segmenter.

This file exists so the daemon can be exercised end to end without torch, a
GPU or a downloaded bundle. It is NOT the demo's model: a site points
`monai_worker.SEGMENTER_MODULE` at its own module (or edits `segmenter()` to
import the bundle directly) and this stub stops being used.

The fake is the smallest one that exercises the whole contract: it returns a
mask of the volume's own shape, which the daemon then packs per frame. That
is what makes the fixture's golden `result.seg.json` reproducible.

`numpy` is the only dependency, and it is already on the path of any machine
that could run the real bundle.
"""

import numpy


class Segmenter(object):
    """One model, loaded once and reused."""

    _shared = None

    @classmethod
    def shared(cls):
        if cls._shared is None:
            cls._shared = cls()
        return cls._shared

    def segment(self, volume, affine):
        """Return a `uint8` mask of the same shape as `volume`.

        The shape is what the daemon validates; the CONTENT is where the
        stub and the bundle differ, and a real bundle replaces this method
        wholesale. The mask marks the middle half of every axis for the
        same reason a threshold does: a region rather than noise, so a
        viewer shows something recognisable.

        The mask marks the middle quarter of the image, and the number of
        marked pixels in that region comes from the slice's own mean value
        (`(mean / 3) mod 3`), so different input gives a different mask. A
        constant region would make every slice identical and let a
        mask/frame mix-up pass unnoticed - exactly the bug class the demo's
        own gate has to see. The region is filled in raster order, so the
        count also decides which pixels carry the mark.
        """
        del affine
        z, rows, columns = volume.shape
        inner_rows = slice(rows // 4, (3 * rows) // 4)
        inner_columns = slice(columns // 4, (3 * columns) // 4)
        height = len(range(rows)[inner_rows])
        width = len(range(columns)[inner_columns])
        region = numpy.zeros((z, height, width), dtype=numpy.uint8)
        for k in range(z):
            flat = region[k].reshape(-1)
            mean = int(volume[k].astype(numpy.float64).mean())
            # The bundled fixture's slice means (~2007, ~1007, ~7) land on
            # three different residues under this divisor, and the result never
            # exceeds the 2x2 region that fixture actually carries.
            coverage = min(flat.size, (mean // 3) % 3)
            flat[:coverage] = 1
        mask = numpy.zeros((z, rows, columns), dtype=numpy.uint8)
        mask[:, inner_rows, inner_columns] = region
        return mask
