/*
 * Copyright (C) 2013 The Android Open Source Project
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *      http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package app.avs.code;

import android.app.AlertDialog;
import android.content.Context;
import android.content.res.ColorStateList;
import android.graphics.Color;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.view.*;
import android.widget.*;

/** Adapted from Plait Gallery's EditorDraw. AVS owns the working bitmap and history. */
final class MarkupPanel {
    interface Listener {
        void selectTool();
        void changeStyle(boolean record);
        void undo();
        void redo();
    }
    private final Ui u;
    private final Context mContext;
    private final Listener listener;
    private static final int[] ICONS = {R.drawable.ps_markup, R.drawable.ps_highlight,
            R.drawable.ps_redact, R.drawable.ps_text};
    private static final int[] LABELS = {R.string.plait_markup_pen, R.string.plait_markup_highlighter,
            R.string.plait_markup_redact, R.string.plait_markup_text};
    private static final int[] INKS = {0xffffffff, 0xff111111, 0xffff746f, 0xff55cf84,
            0xff61aaff, 0xffffd257, 0xffffa053, 0xffff8fd2};

    private final int[] mSizes = {5, 14, 18, 16};
    private final LinearLayout[] mTools = new LinearLayout[ICONS.length];
    /** The eight preset inks, then the custom color (index INKS.length). */
    private final View[] mSwatches = new View[INKS.length + 1];
    private static final int CUSTOM = INKS.length;
    private static final String CUSTOM_PREF = "plait_markup_custom_color";
    private int mCustomInk;
    private boolean mHasCustomInk;
    private ImageButton mUndoButton;
    private ImageButton mRedoButton;
    private SeekBar mSize;
    private TextView mSizeLabel;
    private TextView mSizeValue;
    private HorizontalScrollView mPalette;
    private int mTool;
    private int mInk;

    MarkupPanel(Ui ui, Listener listener) {
        u = ui;
        mContext = u.c;
        this.listener = listener;
        android.content.SharedPreferences prefs = mContext.getSharedPreferences("markup", 0);
        mHasCustomInk = prefs.contains(CUSTOM_PREF);
        mCustomInk = prefs.getInt(CUSTOM_PREF, 0xffff746f);
        mInk = 2;
    }

    static ImageButton tile(Ui u, int icon, CharSequence label, boolean main, View.OnClickListener click) {
        ImageButton button = new ImageButton(u.c);
        button.setImageResource(icon);
        button.setContentDescription(label);
        button.setBackground(new android.graphics.drawable.InsetDrawable(
                u.round(main ? u.acc : u.accSoft, 12), u.dp(4)));
        button.setColorFilter(main ? u.onAcc : u.acc);
        button.setOnClickListener(click);
        button.setLayoutParams(new LinearLayout.LayoutParams(u.dp(48), u.dp(48)));
        return button;
    }

    void history(boolean undo, boolean redo) {
        mUndoButton.setEnabled(undo);
        mRedoButton.setEnabled(redo);
        mUndoButton.setAlpha(undo ? 1f : .4f);
        mRedoButton.setAlpha(redo ? 1f : .4f);
    }
    public View createHeader(Runnable close) {
        LinearLayout header = row();
        header.setPadding(dp(4), 0, dp(8), 0);
        ImageButton dismiss = tile(u, R.drawable.ps_close,
                mContext.getText(android.R.string.cancel), false, v -> close.run());
        header.addView(dismiss, new LinearLayout.LayoutParams(dp(48), dp(48)));
        TextView title = u.text("Markup", 24, u.ink);
        title.setTypeface(Typeface.create("sans-serif-medium", Typeface.NORMAL));
        header.addView(title, new LinearLayout.LayoutParams(0, -2, 1));
        mUndoButton = tile(u, R.drawable.ps_undo,
                mContext.getText(R.string.plait_markup_undo), false, v -> listener.undo());
        mRedoButton = tile(u, R.drawable.ps_redo,
                mContext.getText(R.string.plait_markup_redo), false, v -> listener.redo());
        header.addView(mUndoButton, new LinearLayout.LayoutParams(dp(48), dp(48)));
        header.addView(mRedoButton, new LinearLayout.LayoutParams(dp(48), dp(48)));
        history(false, false);
        header.setBackgroundColor(u.bg);
        return header;
    }

    View createSheet(Runnable cancel, Runnable save) {
        ScrollView scroll = new ScrollView(mContext);
        scroll.setFillViewport(false);
        LinearLayout sheet = new LinearLayout(mContext);
        sheet.setOrientation(LinearLayout.VERTICAL);
        sheet.setPadding(dp(12), dp(10), dp(12), dp(12));
        GradientDrawable surface = rounded(u.surface2, 0);
        int corner = dp(28);
        surface.setCornerRadii(new float[] {corner, corner, corner, corner, 0, 0, 0, 0});
        sheet.setBackground(surface);
        scroll.addView(sheet);

        View handle = new View(mContext);
        handle.setBackground(rounded(u.mute, 2));
        handle.setAlpha(0.4f);
        LinearLayout.LayoutParams grip = new LinearLayout.LayoutParams(dp(32), dp(4));
        grip.gravity = Gravity.CENTER_HORIZONTAL;
        grip.bottomMargin = dp(8);
        sheet.addView(handle, grip);

        LinearLayout tools = row();
        for (int i = 0; i < ICONS.length; i++) {
            final int index = i;
            LinearLayout item = new LinearLayout(mContext);
            item.setOrientation(LinearLayout.VERTICAL);
            item.setGravity(Gravity.CENTER);
            item.setContentDescription(mContext.getText(LABELS[i]));
            item.setFocusable(true);
            item.setOnClickListener(v -> {
                mTool = index;
                listener.selectTool();
                updateControls();
            });
            ImageView icon = new ImageView(mContext);
            icon.setScaleType(ImageView.ScaleType.CENTER);
            icon.setImageResource(ICONS[i]);
            item.addView(icon, new LinearLayout.LayoutParams(dp(40), dp(40)));
            TextView label = text(LABELS[i], 12);
            label.setGravity(Gravity.CENTER);
            label.setPadding(0, dp(4), 0, 0);
            item.addView(label);
            item.setMinimumHeight(dp(64));
            tools.addView(item, new LinearLayout.LayoutParams(0, -2, 1));
            mTools[i] = item;
        }
        sheet.addView(tools);

        LinearLayout controls = new LinearLayout(mContext);
        controls.setOrientation(LinearLayout.VERTICAL);
        controls.setBackground(rounded(u.card, 14));
        LinearLayout.LayoutParams group = new LinearLayout.LayoutParams(-1, -2);
        group.topMargin = dp(8);
        sheet.addView(controls, group);

        LinearLayout slider = row();
        slider.setPadding(dp(12), 0, dp(12), 0);
        mSizeLabel = text(R.string.plait_markup_width, 14);
        mSizeValue = text(0, 12);
        mSize = new SeekBar(mContext);
        mSize.setMin(2);
        ColorStateList accent = ColorStateList.valueOf(u.acc);
        mSize.setProgressTintList(accent);
        mSize.setThumbTintList(accent);
        slider.addView(mSizeLabel);
        slider.addView(mSize, new LinearLayout.LayoutParams(0, dp(48), 1));
        slider.addView(mSizeValue);
        controls.addView(slider);
        mSize.setOnSeekBarChangeListener(new SeekBar.OnSeekBarChangeListener() {

            private boolean tracking, changed;
            @Override public void onStartTrackingTouch(SeekBar bar) { tracking = true; changed = false; }
            @Override public void onProgressChanged(SeekBar bar, int value, boolean user) {
                if (!user) return;
                mSizes[mTool] = value;
                listener.changeStyle(!tracking || !changed);
                changed = true;
                updateSizeLabel();
            }
            @Override public void onStopTrackingTouch(SeekBar bar) { tracking = false; }
        });
        // PlaitOS: cancel and apply as the other tools have them (round tiles, ✕ tonal, ✓ solid), with the inks
        // between them. The inks scroll on narrow displays so every swatch keeps its 48 dp touch target.
        LinearLayout actions = row();
        actions.setMinimumHeight(dp(80));
        actions.addView(tile(u, R.drawable.ps_close,
                mContext.getText(android.R.string.cancel), false, v -> cancel.run()),
                new LinearLayout.LayoutParams(dp(48), dp(48)));
        LinearLayout colors = row();
        mPalette = new HorizontalScrollView(mContext);
        mPalette.setHorizontalScrollBarEnabled(false);
        mPalette.setFillViewport(true);
        mPalette.addView(colors);
        LinearLayout.LayoutParams paletteParams = new LinearLayout.LayoutParams(0, dp(48), 1);
        paletteParams.setMarginStart(dp(4));
        paletteParams.setMarginEnd(dp(4));
        actions.addView(mPalette, paletteParams);
        String[] names = mContext.getResources().getStringArray(R.array.plait_markup_colors);
        for (int i = 0; i <= CUSTOM; i++) {
            final int index = i;
            FrameLayout target = new FrameLayout(mContext);
            target.setMinimumWidth(dp(48));
            target.setContentDescription(i == CUSTOM
                    ? mContext.getText(R.string.plait_markup_custom_color) : names[i]);
            target.setFocusable(true);
            target.setOnClickListener(v -> {
                if (index == CUSTOM) pickCustomInk();
                else useInk(index);
            });
            View swatch = new View(mContext);
            target.addView(swatch, new FrameLayout.LayoutParams(dp(30), dp(30), Gravity.CENTER));
            colors.addView(target, new LinearLayout.LayoutParams(dp(48), dp(48), 1));
            mSwatches[i] = swatch;
        }
        actions.addView(tile(u, R.drawable.ps_check,
                "Apply", true, v -> save.run()),
                new LinearLayout.LayoutParams(dp(48), dp(48)));
        LinearLayout.LayoutParams actionParams = new LinearLayout.LayoutParams(-1, -2);
        actionParams.topMargin = dp(4);
        sheet.addView(actions, actionParams);
        updateControls();
        return scroll;
    }

    private void updateControls() {
        if (mSize == null) return;
        for (int i = 0; i < mTools.length; i++) {
            LinearLayout tool = mTools[i];
            boolean selected = i == mTool;
            tool.setSelected(selected);
            ImageView icon = (ImageView) tool.getChildAt(0);
            icon.setBackground(rounded(selected ? u.accSoft : u.bg, 12));
            icon.setImageTintList(ColorStateList.valueOf(selected ? u.acc : u.mute));
            ((TextView) tool.getChildAt(1)).setTextColor(selected ? u.acc : u.mute);
        }
        // Redact has no ink; the palette's room stays so ✕ and ✓ do not move
        mPalette.setVisibility(tool() == 2 ? View.INVISIBLE : View.VISIBLE);
        mSize.setMax(maxSize());
        mSize.setProgress(mSizes[mTool]);
        updateSizeLabel();
        for (int i = 0; i <= CUSTOM; i++) {
            GradientDrawable fill = rounded(i == CUSTOM ? mCustomInk : INKS[i], 8);
            if (i == CUSTOM && !mHasCustomInk) {
                // No custom color yet: a hue wheel says "pick any color"
                fill.setGradientType(GradientDrawable.SWEEP_GRADIENT);
                fill.setColors(new int[] {0xffff0000, 0xffffff00, 0xff00ff00, 0xff00ffff, 0xff0000ff,
                        0xffff00ff, 0xffff0000});
            }
            fill.setStroke(dp(i == mInk ? 2 : 1), i == mInk ? u.acc : u.mute);
            mSwatches[i].setBackground(fill);
            ((View) mSwatches[i].getParent()).setSelected(i == mInk);
        }
    }


    private void useInk(int index) {
        mInk = index;
        listener.changeStyle(true);
        updateControls();
    }

    void selectText(int size, int color) {
        mSizes[3] = Math.max(2, Math.min(48, size));
        mInk = CUSTOM;
        for (int i = 0; i < INKS.length; i++) if (INKS[i] == color) mInk = i;
        if (mInk == CUSTOM) { mCustomInk = color; mHasCustomInk = true; }
        updateControls();
    }
    private void pickCustomInk() {
        float[] hsv = new float[3];
        Color.colorToHSV(mHasCustomInk ? mCustomInk : ink(), hsv);
        LinearLayout body = new LinearLayout(mContext);
        body.setOrientation(LinearLayout.VERTICAL);
        body.setPadding(dp(24), dp(8), dp(24), 0);
        View preview = new View(mContext);
        body.addView(preview, new LinearLayout.LayoutParams(-1, dp(56)));
        int[] labels = {R.string.plait_markup_hue, R.string.plait_markup_saturation,
                R.string.plait_markup_brightness};
        int[] max = {360, 100, 100};
        SeekBar[] bars = new SeekBar[3];
        // Each track is made once at a fixed 12 dp and recolored in place: a new drawable on every move was laid
        // out at the bar's full 48 dp (thin before the first touch, thick after)
        GradientDrawable[] tracks = new GradientDrawable[3];
        Runnable refresh = () -> {
            int color = Color.HSVToColor(hsv);
            GradientDrawable fill = rounded(color, 12);
            fill.setStroke(dp(1), u.mute);
            preview.setBackground(fill);
            float[] pure = {hsv[0], 1f, 1f};
            float[] gray = {hsv[0], 0f, hsv[2]};
            float[] dark = {hsv[0], hsv[1], 0f};
            float[] bright = {hsv[0], hsv[1], 1f};
            int[][] colors = {
                    {0xffff0000, 0xffffff00, 0xff00ff00, 0xff00ffff, 0xff0000ff, 0xffff00ff, 0xffff0000},
                    {Color.HSVToColor(gray), Color.HSVToColor(new float[] {hsv[0], 1f, hsv[2]})},
                    {Color.HSVToColor(dark), Color.HSVToColor(bright)}};
            for (int i = 0; i < 3; i++) {
                if (tracks[i] == null) {
                    tracks[i] = new GradientDrawable(GradientDrawable.Orientation.LEFT_RIGHT, colors[i]);
                    tracks[i].setCornerRadius(dp(6));
                    bars[i].setProgressDrawable(tracks[i]);
                } else {
                    tracks[i].setColors(colors[i]);
                }
            }
        };
        for (int i = 0; i < 3; i++) {
            final int channel = i;
            TextView label = text(labels[i], 14);
            label.setPadding(0, dp(12), 0, 0);
            body.addView(label);
            SeekBar bar = new SeekBar(mContext);
            bar.setMax(max[i]);
            bar.setMinHeight(dp(12));
            bar.setMaxHeight(dp(12));
            bar.setSplitTrack(false); // no gap around the thumb (it showed the dialog's dark surface)
            bar.setProgress(Math.round(channel == 0 ? hsv[0] : hsv[channel] * 100));
            bar.setThumbTintList(ColorStateList.valueOf(u.acc));
            bar.setContentDescription(mContext.getText(labels[i]));
            bar.setOnSeekBarChangeListener(new SeekBar.OnSeekBarChangeListener() {
                @Override public void onProgressChanged(SeekBar b, int value, boolean fromUser) {
                    if (!fromUser) return;
                    hsv[channel] = channel == 0 ? value : value / 100f;
                    refresh.run();
                }
                @Override public void onStartTrackingTouch(SeekBar b) {}
                @Override public void onStopTrackingTouch(SeekBar b) {}
            });
            body.addView(bar, new LinearLayout.LayoutParams(-1, dp(48)));
            bars[i] = bar;
        }
        refresh.run();
        new AlertDialog.Builder(mContext).setTitle(R.string.plait_markup_custom_color).setView(body)
                .setNegativeButton(android.R.string.cancel, null)
                .setPositiveButton(android.R.string.ok, (ignored, which) -> {
                    mCustomInk = Color.HSVToColor(hsv);
                    mHasCustomInk = true;
                    mContext.getSharedPreferences("markup", 0).edit()
                            .putInt(CUSTOM_PREF, mCustomInk).apply();
                    useInk(CUSTOM);
                }).show();
    }

    private int maxSize() {
        return tool() == 3 ? 48 : 24;
    }

    private void updateSizeLabel() {
        int label = tool() == 3
                ? R.string.plait_markup_size : R.string.plait_markup_width;
        mSizeLabel.setText(label);
        mSize.setContentDescription(mContext.getText(label));
        mSizeValue.setText(mContext.getString(R.string.plait_markup_pixels, mSizes[mTool]));
    }

    int tool() { return mTool; }
    public int size() {
        return mSizes[mTool];
    }

    public int ink() {
        return mInk == CUSTOM ? mCustomInk : INKS[mInk];
    }

    private LinearLayout row() {
        LinearLayout row = new LinearLayout(mContext);
        row.setGravity(Gravity.CENTER_VERTICAL);
        return row;
    }

    private TextView text(int label, int size) {
        TextView text = new TextView(mContext);
        if (label != 0) text.setText(label);
        text.setTextSize(size);
        text.setTextColor(u.ink);
        return text;
    }

    private GradientDrawable rounded(int color, int radius) {
        GradientDrawable shape = new GradientDrawable();
        shape.setColor(color);
        shape.setCornerRadius(dp(radius));
        return shape;
    }

    private int dp(int value) {
        return u.dp(value);
    }
}
