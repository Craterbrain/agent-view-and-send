package app.avs;

import android.content.Context;
import android.graphics.Matrix;
import android.graphics.RectF;
import android.graphics.drawable.Drawable;
import android.view.GestureDetector;
import android.view.MotionEvent;
import android.view.ScaleGestureDetector;
import android.widget.ImageView;

/** An image that fits the screen and can be pinched (up to 6×), dragged, and double-tapped to zoom in or back to fit. */
final class ZoomImage extends ImageView {
    private final Matrix m = new Matrix();
    private float fit = 1f, scale = 1f;
    private final ScaleGestureDetector pinch;
    private final GestureDetector drag;

    ZoomImage(Context c) {
        super(c);
        setScaleType(ScaleType.MATRIX);
        pinch = new ScaleGestureDetector(c, new ScaleGestureDetector.SimpleOnScaleGestureListener() {
            @Override public boolean onScale(ScaleGestureDetector d) {
                float f = Math.max(fit / scale, Math.min(d.getScaleFactor(), fit * 6 / scale));
                scale *= f;
                m.postScale(f, f, d.getFocusX(), d.getFocusY());
                settle();
                return true;
            }
        });
        drag = new GestureDetector(c, new GestureDetector.SimpleOnGestureListener() {
            @Override public boolean onScroll(MotionEvent e1, MotionEvent e2, float dx, float dy) { m.postTranslate(-dx, -dy); settle(); return true; }
            @Override public boolean onDoubleTap(MotionEvent e) {
                if (scale > fit * 1.05f) fitToView();
                else { float f = fit * 2.5f / scale; scale *= f; m.postScale(f, f, e.getX(), e.getY()); settle(); }
                return true;
            }
        });
    }

    @Override protected void onSizeChanged(int w, int h, int ow, int oh) { super.onSizeChanged(w, h, ow, oh); fitToView(); }

    @Override public void setImageDrawable(Drawable d) { super.setImageDrawable(d); fitToView(); }

    private void fitToView() {
        Drawable d = getDrawable();
        if (d == null || getWidth() == 0) return;
        float dw = d.getIntrinsicWidth(), dh = d.getIntrinsicHeight();
        fit = scale = Math.min(getWidth() / dw, getHeight() / dh);
        m.reset();
        m.postScale(scale, scale);
        m.postTranslate((getWidth() - dw * scale) / 2, (getHeight() - dh * scale) / 2);
        setImageMatrix(m);
    }

    /** Keeps the image on screen: centred when smaller than the view, edges at the view's edges when larger. */
    private void settle() {
        Drawable d = getDrawable();
        if (d == null) return;
        RectF r = new RectF(0, 0, d.getIntrinsicWidth(), d.getIntrinsicHeight());
        m.mapRect(r);
        float dx = 0, dy = 0;
        if (r.width() <= getWidth()) dx = (getWidth() - r.width()) / 2 - r.left;
        else if (r.left > 0) dx = -r.left; else if (r.right < getWidth()) dx = getWidth() - r.right;
        if (r.height() <= getHeight()) dy = (getHeight() - r.height()) / 2 - r.top;
        else if (r.top > 0) dy = -r.top; else if (r.bottom < getHeight()) dy = getHeight() - r.bottom;
        m.postTranslate(dx, dy);
        setImageMatrix(m);
    }

    @Override public boolean onTouchEvent(MotionEvent e) {
        pinch.onTouchEvent(e);
        if (!pinch.isInProgress()) drag.onTouchEvent(e);
        return true;
    }
}
