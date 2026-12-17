package app.avs.code;

import android.content.Context;
import android.content.res.Configuration;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.os.Build;
import android.util.TypedValue;
import android.view.Gravity;
import android.view.View;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;

/** Graphite, refined (the PlaitOS / AVS style): tonal surfaces stepping up, one accent (the wallpaper's on Android 12+). */
final class Ui {
    final Context c;
    final boolean dark;
    final int bg, card, surface2, ink, mute, line, acc, onAcc, accSoft, bubble, codeBg, danger, success;

    Ui(Context c) {
        this.c = c;
        dark = (c.getResources().getConfiguration().uiMode & Configuration.UI_MODE_NIGHT_MASK) == Configuration.UI_MODE_NIGHT_YES;
        bg = dark ? 0xff15171a : 0xfff3f4f6;
        card = dark ? 0xff1e2125 : 0xffffffff;
        surface2 = dark ? 0xff272b30 : 0xffeceef1;
        ink = dark ? 0xffeceef1 : 0xff1b1d21;
        mute = dark ? 0xffb0b7c1 : 0xff464e58;
        line = dark ? 0x14eceef1 : 0x171b1d21;
        int a = dark ? 0xff84b0e0 : 0xff2c68ae;
        if (Build.VERSION.SDK_INT >= 31) {
            try { a = c.getColor(dark ? android.R.color.system_accent1_200 : android.R.color.system_accent1_600); } catch (Exception ignored) { }
        }
        acc = a;
        onAcc = dark ? 0xff0e1a28 : 0xffffffff;
        accSoft = (a & 0x00ffffff) | (dark ? 0x29000000 : 0x1f000000);
        bubble = dark ? 0xff31363c : 0xffe0e3e8;
        codeBg = dark ? 0xff101214 : 0xffeceef1;
        danger = dark ? 0xffee8e85 : 0xffb0352b;
        success = dark ? 0xff7ccaa0 : 0xff25744b;
    }

    int dp(float v) { return Math.round(TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_DIP, v, c.getResources().getDisplayMetrics())); }

    GradientDrawable round(int color, float radiusDp) {
        GradientDrawable g = new GradientDrawable();
        g.setColor(color);
        g.setCornerRadius(dp(radiusDp));
        return g;
    }

    TextView text(CharSequence s, float sp, int color) {
        TextView t = new TextView(c);
        t.setText(s);
        t.setTextSize(TypedValue.COMPLEX_UNIT_SP, sp);
        t.setTextColor(color);
        t.setLineSpacing(0, 1.18f);
        return t;
    }

    TextView bold(TextView t) { t.setTypeface(Typeface.create("sans-serif-medium", Typeface.NORMAL)); return t; }

    TextView mono(CharSequence s, float sp) {
        TextView t = text(s, sp, ink);
        t.setTypeface(Typeface.MONOSPACE);
        t.setTextIsSelectable(true);
        return t;
    }

    /** A filled (primary) or tonal button: no outlines, rounded, 48 dp touch height. */
    Button button(String label, boolean primary, View.OnClickListener l) {
        Button b = new Button(c);
        b.setText(label);
        b.setAllCaps(false);
        b.setTextSize(TypedValue.COMPLEX_UNIT_SP, 15);
        b.setTypeface(Typeface.create("sans-serif-medium", Typeface.NORMAL));
        b.setTextColor(primary ? onAcc : ink);
        b.setBackground(round(primary ? acc : surface2, 24));
        b.setStateListAnimator(null);
        b.setMinHeight(dp(44));
        b.setMinimumHeight(dp(44));
        b.setPadding(dp(18), 0, dp(18), 0);
        b.setOnClickListener(l);
        return b;
    }

    TextView chip(String label, View.OnClickListener l) {
        TextView t = text(label, 13, ink);
        t.setBackground(round(surface2, 16));
        t.setPadding(dp(12), dp(7), dp(12), dp(7));
        t.setGravity(Gravity.CENTER);
        t.setOnClickListener(l);
        return t;
    }

    LinearLayout column() { LinearLayout l = new LinearLayout(c); l.setOrientation(LinearLayout.VERTICAL); return l; }

    LinearLayout row() {
        LinearLayout l = new LinearLayout(c);
        l.setOrientation(LinearLayout.HORIZONTAL);
        l.setGravity(Gravity.CENTER_VERTICAL);
        return l;
    }

    /** Scrolls content once it is taller than fraction of the window (which shrinks with the keyboard), so a tall
     *  card at the bottom of a screen never pushes its own buttons off it or squeezes out the transcript above. */
    ScrollView capped(View content, float fraction) {
        ScrollView s = new ScrollView(c) {
            @Override protected void onMeasure(int w, int h) {
                int window = getRootView().getHeight();
                int max = (int) ((window > 0 ? window : getResources().getDisplayMetrics().heightPixels) * fraction);
                if (MeasureSpec.getMode(h) == MeasureSpec.UNSPECIFIED || MeasureSpec.getSize(h) > max)
                    h = MeasureSpec.makeMeasureSpec(max, MeasureSpec.AT_MOST);
                super.onMeasure(w, h);
            }
        };
        s.setVerticalScrollBarEnabled(true);
        s.addView(content);
        return s;
    }

    static LinearLayout.LayoutParams lp(int w, int h) { return new LinearLayout.LayoutParams(w, h); }

    static LinearLayout.LayoutParams weight(float w) {
        return new LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, w);
    }

    LinearLayout.LayoutParams margins(int w, int h, int l, int t, int r, int b) {
        LinearLayout.LayoutParams p = new LinearLayout.LayoutParams(w, h);
        p.setMargins(dp(l), dp(t), dp(r), dp(b));
        return p;
    }
}
