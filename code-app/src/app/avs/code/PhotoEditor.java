package app.avs.code;

import android.app.AlertDialog;
import android.app.Dialog;
import android.content.Context;
import android.graphics.*;
import android.view.*;
import android.widget.*;
import java.util.ArrayList;

/** A per-dialog working copy. Never paint into a bitmap owned by a transcript or terminal. */
final class PhotoEditor implements MarkupPanel.Listener {
    private final Ui u;
    private final Dialog dialog;
    private final PhotoView photo;
    private final LinearLayout bar;
    private final View header, options;
    private final MarkupPanel panel;
    private final Surface surface;
    private Bitmap image;
    private boolean editing, cropping, dirty, adding;
    private final ArrayList<Mark> marks = new ArrayList<>();
    private final java.util.ArrayDeque<ArrayList<Mark>> undo = new java.util.ArrayDeque<>(), redo = new java.util.ArrayDeque<>();
    private Mark selected;

    PhotoEditor(Context context, Dialog dialog, PhotoView photo) {
        this.photo = photo;
        this.dialog = dialog;
        u = new Ui(context);
        LinearLayout root = u.column();
        root.setBackgroundColor(Color.BLACK);
        surface = new Surface(context);
        surface.setVisibility(View.GONE);
        panel = new MarkupPanel(u, this);
        header = panel.createHeader(this::close);
        header.setVisibility(View.GONE);
        root.addView(header, -1, u.dp(56));
        root.addView(photo, new LinearLayout.LayoutParams(-1, 0, 1));
        root.addView(surface, new LinearLayout.LayoutParams(-1, 0, 1));
        options = panel.createSheet(this::close, () -> finish(true));
        options.setVisibility(View.GONE);
        root.addView(options, -1, -2);
        bar = u.row();
        bar.setBackgroundColor(u.surface2);
        root.addView(bar, -1, u.dp(80));
        dialog.setContentView(root);
        dialog.setOnKeyListener((d, key, event) -> {
            if (key != KeyEvent.KEYCODE_BACK) return false;
            if (event.getAction() == KeyEvent.ACTION_UP) close();
            return true;
        });
        dialog.setCancelable(false);
        controls();
    }

    void setPhoto(Bitmap bitmap) {
        image = bitmap;
        controls();
    }

    void close() {
        if (adding) return;
        if (editing) { finish(false); return; }
        if (!dirty) { dialog.dismiss(); return; }
        new AlertDialog.Builder(u.c).setTitle("Discard edits?")
                .setPositiveButton("Discard", (d, i) -> dialog.dismiss())
                .setNegativeButton("Keep editing", null).show();
    }

    private void action(int icon, String label, boolean enabled, Runnable run) {
        LinearLayout button = u.column();
        button.setGravity(Gravity.CENTER);
        button.setContentDescription(label);
        ImageView glyph = new ImageView(u.c);
        glyph.setImageResource(icon);
        glyph.setColorFilter(u.acc);
        button.addView(glyph, u.dp(24), u.dp(24));
        TextView caption = u.text(label, 12, u.ink);
        caption.setGravity(Gravity.CENTER);
        button.addView(caption, -1, -2);
        button.setOnClickListener(v -> run.run());
        button.setEnabled(enabled && !adding);
        button.setAlpha(button.isEnabled() ? 1 : .4f);
        bar.addView(button, new LinearLayout.LayoutParams(0, -1, 1));
    }

    private void controls() {
        bar.removeAllViews();
        if (!editing) {
            action(R.drawable.ps_close, "Close", true, this::close);
            action(R.drawable.ps_crop, "Crop", image != null, () -> begin(true));
            action(R.drawable.ps_markup, "Markup", image != null, () -> begin(false));
            action(R.drawable.ic_add, adding ? "Adding…" : "Add", image != null, this::add);
            return;
        }
        if (!cropping) {
            panel.history(!undo.isEmpty(), !redo.isEmpty());
            return;
        }
        bar.addView(MarkupPanel.tile(u, R.drawable.ps_close, "Cancel", false, v -> close()));
        TextView ratio = u.text("Crop  ▾", 16, u.ink);
        ratio.setGravity(Gravity.CENTER);
        ratio.setOnClickListener(v -> {
            PopupMenu menu = new PopupMenu(u.c, v);
            String[] names = {"1:1", "4:3", "3:4", "5:7", "7:5", "Free", "Original", "Reset"};
            float[] ratios = {1, 4f/3, 3f/4, 5f/7, 7f/5, 0, (float) image.getWidth()/image.getHeight(), 0};
            for (int i = 0; i < names.length; i++) menu.getMenu().add(0, i, i, names[i]);
            menu.setOnMenuItemClickListener(item -> {
                int i = item.getItemId();
                if (i == 7) surface.resetCrop();
                else surface.setRatio(ratios[i]);
                ratio.setText((i == 7 ? "Crop" : names[i]) + "  ▾");
                return true;
            });
            menu.show();
        });
        bar.addView(ratio, new LinearLayout.LayoutParams(0, -1, 1));
        bar.addView(MarkupPanel.tile(u, R.drawable.ps_check, "Apply", true, v -> finish(true)));
    }

    private ArrayList<Mark> snapshot() {
        ArrayList<Mark> copy = new ArrayList<>();
        for (Mark m : marks) {
            // Completed paths are immutable. Text alone can move or change style.
            if (m.kind != 3) copy.add(m);
            else {
                Mark text = new Mark(3, m.ink, m.width, m.x, m.y);
                text.text = m.text;
                copy.add(text);
            }
        }
        return copy;
    }

    private void record() {
        undo.push(snapshot());
        redo.clear();
        panel.history(true, false);
    }

    private void restore(java.util.ArrayDeque<ArrayList<Mark>> from, java.util.ArrayDeque<ArrayList<Mark>> to) {
        if (from.isEmpty()) return;
        to.push(snapshot());
        marks.clear();
        marks.addAll(from.pop());
        selectTool();
        controls();
    }

    @Override public void undo() { restore(undo, redo); }
    @Override public void redo() { restore(redo, undo); }
    @Override public void selectTool() { selected = null; surface.invalidate(); }
    @Override public void changeStyle(boolean checkpoint) {
        if (selected == null) return;
        if (checkpoint) record();
        selected.ink = panel.ink();
        selected.width = u.dp(panel.size()) / surface.scale;
        surface.position(selected);
        surface.invalidate();
    }

    private void begin(boolean crop) {
        editing = true;
        cropping = crop;
        photo.setVisibility(View.GONE);
        surface.setVisibility(View.VISIBLE);
        surface.resetCrop();
        options.setVisibility(crop ? View.GONE : View.VISIBLE);
        header.setVisibility(crop ? View.GONE : View.VISIBLE);
        bar.setVisibility(crop ? View.VISIBLE : View.GONE);
        bar.setPadding(crop ? u.dp(12) : 0, 0, crop ? u.dp(12) : 0, 0);
        controls();
    }

    private void finish(boolean apply) {
        if (apply && (cropping || !marks.isEmpty())) {
            Bitmap result;
            try {
                if (cropping) {
                    Rect r = new Rect();
                    surface.crop.roundOut(r);
                    r.intersect(0, 0, image.getWidth(), image.getHeight());
                    result = Bitmap.createBitmap(image, r.left, r.top, r.width(), r.height());
                } else {
                    result = image.copy(Bitmap.Config.ARGB_8888, true);
                    surface.paintMarks(new Canvas(result));
                }
            } catch (OutOfMemoryError error) {
                Toast.makeText(u.c, "Not enough memory to edit this photo", Toast.LENGTH_SHORT).show();
                return;
            }
            dirty |= result != image;
            photo.setImageBitmap(result);
        }
        marks.clear();
        undo.clear();
        redo.clear();
        selected = null;
        header.setVisibility(View.GONE);
        bar.setVisibility(View.VISIBLE);
        bar.setPadding(0, 0, 0, 0);
        surface.current = null;
        surface.mosaic = null;
        editing = false;
        options.setVisibility(View.GONE);
        surface.setVisibility(View.GONE);
        photo.setVisibility(View.VISIBLE);
        controls();
    }

    private void add() {
        adding = true;
        controls();
        ((Main) u.c).addPhoto(image, success -> {
            adding = false;
            if (success) dialog.dismiss();
            else controls();
        });
    }

    private static final class Mark {
        final int kind;
        int ink;
        float width;
        final Path path = new Path();
        float x, y;
        String text;

        Mark(int kind, int ink, float width, float x, float y) {
            this.kind = kind;
            this.ink = ink;
            this.width = width;
            this.x = x;
            this.y = y;
            path.moveTo(x, y);
        }
    }

    /** Preview and output share image coordinates, including after a rotation or earlier crop. */
    private final class Surface extends View {
        final RectF crop = new RectF();
        final Paint sampling = new Paint(Paint.FILTER_BITMAP_FLAG);
        final Paint paint = new Paint(Paint.ANTI_ALIAS_FLAG);
        final RectF bounds = new RectF();
        float scale, lastX, lastY;
        int edges;
        float ratio;
        boolean moving, moved;
        float offsetX, offsetY;
        Mark current;
        Shader mosaic;

        float zoom = 1, panX, panY, focusX, focusY;
        boolean navigating;
        final ScaleGestureDetector pinch;

        Surface(Context context) {
            super(context);
            pinch = new ScaleGestureDetector(context, new ScaleGestureDetector.SimpleOnScaleGestureListener() {
                @Override public boolean onScaleBegin(ScaleGestureDetector d) {
                    focusX = d.getFocusX();
                    focusY = d.getFocusY();
                    return true;
                }

                @Override public boolean onScale(ScaleGestureDetector d) {
                    float next = clamp(zoom * d.getScaleFactor(), 1, 8);
                    float x = getWidth()/2f, y = getHeight()/2f;
                    panX = d.getFocusX()-x + (x+panX-focusX)*next/zoom;
                    panY = d.getFocusY()-y + (y+panY-focusY)*next/zoom;
                    focusX = d.getFocusX();
                    focusY = d.getFocusY();
                    zoom = next;
                    invalidate();
                    return true;
                }
            });
            pinch.setQuickScaleEnabled(false);
        }

        private void handle(Canvas canvas, float x, float y, int mask) {
            if (edges != 0 && (edges & mask) != mask) return;
            paint.setColor(Color.WHITE);
            canvas.drawCircle(x, y, u.dp(17.5f)/scale, paint);
            paint.setColor(u.acc);
            canvas.drawCircle(x, y, u.dp(15.5f)/scale, paint);
        }

        void resetCrop() {
            zoom = 1;
            panX = panY = 0;
            navigating = moving = false;
            edges = 0;
            ratio = 0;
            crop.set(0, 0, image.getWidth(), image.getHeight());
            mosaic = null;
            invalidate();
        }

        @Override protected void onDraw(Canvas canvas) {
            float w = image.getWidth(), h = image.getHeight();
            int gap = cropping ? u.dp(19) : 0;
            scale = zoom * Math.min((getWidth() - 2 * gap) / w, (getHeight() - 2 * gap) / h);
            if (scale <= 0) return;
            bounds.set(0, 0, w * scale, h * scale);
            bounds.offset((getWidth() - bounds.width()) / 2, (getHeight() - bounds.height()) / 2);
            float dx = Math.max(0, -bounds.left), dy = Math.max(0, -bounds.top);
            panX = clamp(panX, -dx, dx);
            panY = clamp(panY, -dy, dy);
            bounds.offset(panX, panY);
            canvas.save();
            canvas.translate(bounds.left, bounds.top);
            canvas.scale(scale, scale);
            canvas.drawBitmap(image, null, new RectF(0, 0, w, h), sampling);
            if (cropping) {
                canvas.save();
                canvas.clipOutRect(crop);
                paint.setStyle(Paint.Style.FILL);
                paint.setColor(0x88000000);
                canvas.drawRect(0, 0, w, h, paint);
                canvas.restore();
                paint.setStyle(Paint.Style.STROKE);
                paint.setColor(Color.WHITE);
                paint.setStrokeWidth(u.dp(1) / scale);
                canvas.drawRect(crop, paint);
                paint.setAlpha(145);
                for (int i = 1; i < 3; i++) {
                    float x = crop.left + crop.width() * i / 3, y = crop.top + crop.height() * i / 3;
                    canvas.drawLine(x, crop.top, x, crop.bottom, paint);
                    canvas.drawLine(crop.left, y, crop.right, y, paint);
                }
                paint.setColor(Color.WHITE);
                paint.setStyle(Paint.Style.FILL);
                if (ratio == 0) {
                    handle(canvas, crop.centerX(), crop.top, 4);
                    handle(canvas, crop.centerX(), crop.bottom, 8);
                    handle(canvas, crop.left, crop.centerY(), 1);
                    handle(canvas, crop.right, crop.centerY(), 2);
                } else {
                    handle(canvas, crop.left, crop.top, 5);
                    handle(canvas, crop.right, crop.top, 6);
                    handle(canvas, crop.left, crop.bottom, 9);
                    handle(canvas, crop.right, crop.bottom, 10);
                }
            } else {
                canvas.clipRect(0, 0, w, h);
                paintMarks(canvas);
                if (selected != null) {
                    RectF box = textBox(selected);
                    box.inset(-u.dp(2)/scale, -u.dp(2)/scale);
                    Paint outline = new Paint(Paint.ANTI_ALIAS_FLAG);
                    outline.setStyle(Paint.Style.STROKE);
                    outline.setStrokeWidth(u.dp(1)/scale);
                    outline.setColor(u.acc);
                    outline.setPathEffect(new DashPathEffect(new float[]{u.dp(5)/scale, u.dp(3)/scale}, 0));
                    canvas.drawRect(box, outline);
                }
            }
            canvas.restore();
        }

        // Adapted from Plait Gallery's ImageFilterDraw (AOSP, Apache-2.0).
        private Shader pixels() {
            if (mosaic == null) {
                float block = Math.max(image.getWidth(), image.getHeight()) / 24f;
                int w = Math.max(1, Math.round(image.getWidth() / block));
                int h = Math.max(1, Math.round(image.getHeight() / block));
                Bitmap small = Bitmap.createScaledBitmap(image, w, h, true);
                mosaic = new BitmapShader(small, Shader.TileMode.CLAMP, Shader.TileMode.CLAMP);
                Matrix m = new Matrix();
                m.setScale((float) image.getWidth() / w, (float) image.getHeight() / h);
                mosaic.setLocalMatrix(m);
            }
            return mosaic;
        }

        void paintMarks(Canvas canvas) {
            for (Mark mark : marks) drawMark(canvas, mark);
            if (current != null) drawMark(canvas, current);
        }

        private void drawMark(Canvas c, Mark mark) {
            paint.setStyle(Paint.Style.FILL);
            paint.setColor(mark.ink);
            if (mark.kind == 3) {
                paint.setTextSize(mark.width);
                float available = image.getWidth() - mark.x;
                paint.setTextScaleX(Math.min(1f, available / Math.max(1, paint.measureText(mark.text))));
                c.drawText(mark.text, mark.x, mark.y, paint);
                paint.setTextScaleX(1f);
                return;
            }
            if (mark.kind == 1) paint.setAlpha(97);
            if (mark.kind == 2) paint.setShader(pixels());
            if (mark.path.isEmpty()) c.drawCircle(mark.x, mark.y, mark.width / 2, paint);
            else {
                paint.setStyle(Paint.Style.STROKE);
                paint.setStrokeCap(Paint.Cap.ROUND);
                paint.setStrokeJoin(Paint.Join.ROUND);
                paint.setStrokeWidth(mark.width);
                c.drawPath(mark.path, paint);
            }
            paint.setShader(null);
        }

        private float clamp(float value, float min, float max) {
            return Math.max(min, Math.min(max, value));
        }

        void setRatio(float value) {
            ratio = value;
            if (ratio > 0) {
                float w = Math.min(image.getWidth(), image.getHeight() * ratio);
                float h = w / ratio;
                crop.set(0, 0, w, h);
                crop.offset((image.getWidth()-w)/2, (image.getHeight()-h)/2);
            }
            invalidate();
        }

        private void adjust(float x, float y) {
            if (ratio > 0 && edges != 0) {
                boolean left = (edges & 1) != 0, top = (edges & 4) != 0;
                float ox = left ? crop.right : crop.left, oy = top ? crop.bottom : crop.top;
                float maxW = (edges & 3) == 0 ? 2 * Math.min(crop.centerX(), image.getWidth()-crop.centerX())
                        : left ? ox : image.getWidth()-ox;
                float maxH = (edges & 12) == 0 ? 2 * Math.min(crop.centerY(), image.getHeight()-crop.centerY())
                        : top ? oy : image.getHeight()-oy;
                float w = (edges & 3) == 0 ? Math.abs(y-oy)*ratio : Math.abs(x-ox);
                if ((edges & 3) != 0 && (edges & 12) != 0) w = (w + Math.abs(y-oy)*ratio)/2;
                w = Math.min(Math.min(maxW, maxH*ratio), Math.max(u.dp(40)/scale, w));
                float h = w / ratio;
                float l = (edges & 3) == 0 ? crop.centerX()-w/2 : left ? ox-w : ox;
                float t = (edges & 12) == 0 ? crop.centerY()-h/2 : top ? oy-h : oy;
                crop.set(l, t, l+w, t+h);
                return;
            }
            float min = Math.min(u.dp(40) / scale, Math.min(image.getWidth(), image.getHeight()));
            if (edges == 0) crop.offset(clamp(x - lastX, -crop.left, image.getWidth() - crop.right),
                    clamp(y - lastY, -crop.top, image.getHeight() - crop.bottom));
            if ((edges & 1) != 0) crop.left = clamp(x, 0, crop.right - min);
            if ((edges & 2) != 0) crop.right = clamp(x, crop.left + min, image.getWidth());
            if ((edges & 4) != 0) crop.top = clamp(y, 0, crop.bottom - min);
            if ((edges & 8) != 0) crop.bottom = clamp(y, crop.top + min, image.getHeight());
        }

        private RectF textBox(Mark m) {
            paint.setTextSize(m.width);
            return new RectF(m.x, m.y + paint.ascent(), m.x + Math.min(image.getWidth(), paint.measureText(m.text)),
                    m.y + paint.descent());
        }

        void position(Mark m) {
            RectF box = textBox(m);
            m.x = clamp(m.x, 0, image.getWidth()-box.width());
            m.y = clamp(m.y, -paint.ascent(), image.getHeight()-paint.descent());
        }

        private void commit(Mark mark) {
            record();
            marks.add(mark);
            invalidate();
        }

        private void startText(Mark mark) {
            selected = null;
            for (int i = marks.size()-1; i >= 0; i--) {
                Mark m = marks.get(i);
                if (m.kind != 3) continue;
                RectF box = textBox(m);
                box.inset(-u.dp(6)/scale, -u.dp(6)/scale);
                if (!box.contains(mark.x, mark.y)) continue;
                selected = m;
                panel.selectText(Math.round(m.width*scale/getResources().getDisplayMetrics().density), m.ink);
                moving = true;
                moved = false;
                offsetX = m.x - mark.x;
                offsetY = m.y - mark.y;
                return;
            }
            EditText input = new EditText(u.c);
            input.setSingleLine();
            input.setFilters(new android.text.InputFilter[]{new android.text.InputFilter.LengthFilter(80)});
            FrameLayout body = new FrameLayout(u.c);
            body.setPadding(u.dp(20), 0, u.dp(20), 0);
            body.addView(input, -1, -2);
            AlertDialog prompt = new AlertDialog.Builder(u.c).setTitle("Add text").setView(body)
                    .setNegativeButton("Cancel", null).setPositiveButton("Add", (d, i) -> {
                        mark.text = input.getText().toString().trim();
                        if (mark.text.isEmpty()) return;
                        paint.setTextSize(mark.width);
                        mark.y -= paint.ascent();
                        position(mark);
                        selected = mark;
                        commit(mark);
                    }).create();
            input.requestFocus();
            prompt.getWindow().setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_STATE_ALWAYS_VISIBLE);
            prompt.show();
        }

        @Override public boolean onTouchEvent(MotionEvent event) {
            if (scale <= 0) return false;
            if (!cropping) {
                pinch.onTouchEvent(event);
                if (event.getActionMasked() == MotionEvent.ACTION_DOWN) navigating = false;
                if (event.getPointerCount() > 1) {
                    navigating = true;
                    current = null;
                    moving = false;
                    invalidate();
                }
                if (navigating) return true;
            }
            float x = clamp((event.getX() - bounds.left) / scale, 0, image.getWidth());
            float y = clamp((event.getY() - bounds.top) / scale, 0, image.getHeight());
            int action = event.getActionMasked();
            if (action == MotionEvent.ACTION_DOWN) {
                if (cropping) {
                    float hit = u.dp(24) / scale;
                    edges = 0;
                    if (x < crop.left + hit || x > crop.right - hit) edges |= x < crop.centerX() ? 1 : 2;
                    if (y < crop.top + hit || y > crop.bottom - hit) edges |= y < crop.centerY() ? 4 : 8;
                    if (ratio > 0 && ((edges & 3) == 0 || (edges & 12) == 0)) edges = 0;
                } else {
                    if (!bounds.contains(event.getX(), event.getY())) return false;
                    Mark mark = new Mark(panel.tool(), panel.ink(), u.dp(panel.size()) / scale, x, y);
                    if (panel.tool() == 3) startText(mark);
                    else current = mark;
                }
            } else if (action == MotionEvent.ACTION_MOVE || action == MotionEvent.ACTION_UP) {
                if (cropping) {
                    if (x != lastX || y != lastY) adjust(x, y);
                } else if (moving && selected != null) {
                    if (action == MotionEvent.ACTION_MOVE) {
                        if (!moved) record();
                        moved = true;
                        selected.x = x + offsetX;
                        selected.y = y + offsetY;
                        position(selected);
                    } else moving = false;
                } else if (current != null) {
                    for (int i = 0; i < event.getHistorySize(); i++)
                        current.path.lineTo((event.getHistoricalX(i)-bounds.left)/scale,
                                (event.getHistoricalY(i)-bounds.top)/scale);
                    if (x != lastX || y != lastY) current.path.lineTo(x, y);
                    if (action == MotionEvent.ACTION_UP) { commit(current); current = null; }
                }
            } else if (action == MotionEvent.ACTION_CANCEL) { current = null; moving = false; }
            if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) edges = 0;
            lastX = x;
            lastY = y;
            invalidate();
            return true;
        }
    }
}
