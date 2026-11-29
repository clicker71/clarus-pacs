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
        """
        del affine
        z, rows, columns = volume.shape
        mask = numpy.zeros((z, rows, columns), dtype=numpy.uint8)
        mask[z // 4 : (3 * z) // 4, rows // 4 : (3 * rows) // 4, columns // 4 : (3 * columns) // 4] = 1
        return mask
