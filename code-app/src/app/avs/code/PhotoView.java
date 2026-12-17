package app.avs.code;

import android.app.Dialog;
import android.content.Context;
import android.graphics.Bitmap;
import android.graphics.Matrix;
import android.view.GestureDetector;
import android.view.MotionEvent;
import android.view.ScaleGestureDetector;
import android.widget.ImageView;

/** Full-screen viewer shared by chat attachments and terminal inserts. */
final class PhotoView extends ImageView {
    private final Matrix transform = new Matrix();
    private final GestureDetector gestures;
    private final ScaleGestureDetector pinch;
    private PhotoEditor editor;
    private float zoom = 1, x, y;

    static PhotoView open(Context context, Bitmap bitmap) {
        Dialog dialog = new Dialog(context, android.R.style.Theme_Black_NoTitleBar_Fullscreen);
        PhotoView photo = new PhotoView(context);
        photo.editor = new PhotoEditor(context, dialog, photo);
        photo.setOnClickListener(v -> photo.editor.close());
        if (bitmap != null) photo.setImageBitmap(bitmap);
        dialog.show();
        return photo;
    }

    private PhotoView(Context context) {
        super(context);
        setScaleType(ScaleType.MATRIX);
        setBackgroundColor(0xff000000);
        setContentDescription("Photo. Pinch or double-tap to zoom. Tap once to close.");
        pinch = new ScaleGestureDetector(context, new ScaleGestureDetector.SimpleOnScaleGestureListener() {
            @Override public boolean onScale(ScaleGestureDetector d) {
                zoomTo(zoom * d.getScaleFactor(), d.getFocusX(), d.getFocusY());
                return true;
            }
        });
        pinch.setQuickScaleEnabled(false);
        gestures = new GestureDetector(context, new GestureDetector.SimpleOnGestureListener() {
            @Override public boolean onDown(MotionEvent e) { return true; }
            @Override public boolean onSingleTapConfirmed(MotionEvent e) { return performClick(); }
            @Override public boolean onDoubleTap(MotionEvent e) {
                zoomTo(zoom > 1 ? 1 : 3, e.getX(), e.getY());
                return true;
            }
            @Override public boolean onScroll(MotionEvent start, MotionEvent e, float dx, float dy) {
                if (zoom > 1 && e.getPointerCount() == 1 && !pinch.isInProgress()) {
                    x -= dx;
                    y -= dy;
                    update();
                }
                return true;
            }
        });
        gestures.setIsLongpressEnabled(false);
    }

    @Override public boolean onTouchEvent(MotionEvent e) {
        pinch.onTouchEvent(e);
        gestures.onTouchEvent(e);
        return true;
    }

    @Override public void setImageBitmap(Bitmap bitmap) {
        super.setImageBitmap(bitmap);
        zoom = 1;
        if (editor != null) editor.setPhoto(bitmap);
        update();
    }

    @Override protected void onSizeChanged(int w, int h, int oldW, int oldH) {
        super.onSizeChanged(w, h, oldW, oldH);
        zoom = 1;
        update();
    }

    private void zoomTo(float target, float focusX, float focusY) {
        float next = Math.max(1, Math.min(8, target));
        x = focusX + (x - focusX) * next / zoom;
        y = focusY + (y - focusY) * next / zoom;
        zoom = next;
        update();
    }

    // Centre the short axis and prevent dragging either edge past the viewport.
    private static float bound(float position, float spare) {
        return spare >= 0 ? spare / 2 : Math.max(spare, Math.min(0, position));
    }

    private void update() {
        if (getDrawable() == null || getWidth() == 0 || getHeight() == 0) return;
        float w = getDrawable().getIntrinsicWidth(), h = getDrawable().getIntrinsicHeight();
        float scale = Math.min(getWidth() / w, getHeight() / h) * zoom;
        x = bound(x, getWidth() - w * scale);
        y = bound(y, getHeight() - h * scale);
        transform.setScale(scale, scale);
        transform.postTranslate(x, y);
        setImageMatrix(transform);
    }
}
