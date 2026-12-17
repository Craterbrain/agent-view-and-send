package app.avs.code;

import android.view.Gravity;
import android.view.View;
import android.widget.FrameLayout;
import android.widget.ImageButton;
import android.widget.ListView;
import android.widget.ScrollView;

/** Float over the transcript so the composer and the visible message positions stay put. */
final class ChatScroll {
    static View wrap(Ui u, ScrollView scroll) {
        FrameLayout frame = wrap(u, scroll, () -> scroll.scrollTo(0, scroll.getChildAt(0).getHeight()));
        scroll.setOnScrollChangeListener((v, x, y, oldX, oldY) -> update(frame, scroll));
        scroll.getChildAt(0).addOnLayoutChangeListener((v, l, t, r, b, ol, ot, or, ob) -> update(frame, scroll));
        return frame;
    }

    static View wrap(Ui u, ListView list) {
        FrameLayout frame = wrap(u, list, () -> {
            if (list.getCount() == 0) return;
            // Align the bottom even when the last response is taller than the viewport.
            int position = list.getCount() - 1;
            View last = list.getChildAt(position - list.getFirstVisiblePosition());
            if (last == null) {
                last = list.getAdapter().getView(position, null, list);
                int width = list.getWidth() - list.getPaddingLeft() - list.getPaddingRight();
                last.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
                        View.MeasureSpec.makeMeasureSpec(0, View.MeasureSpec.UNSPECIFIED));
            }
            list.setSelectionFromTop(position, list.getHeight() - list.getPaddingTop()
                    - list.getPaddingBottom() - last.getMeasuredHeight());
        });
        list.setOnScrollListener(new android.widget.AbsListView.OnScrollListener() {
            @Override public void onScrollStateChanged(android.widget.AbsListView v, int state) {}
            @Override public void onScroll(android.widget.AbsListView v, int first, int visible, int total) {
                update(frame, list);
            }
        });
        return frame;
    }

    private static FrameLayout wrap(Ui u, View transcript, Runnable jump) {
        FrameLayout frame = new FrameLayout(u.c);
        frame.addView(transcript, -1, -1);
        ImageButton button = new ImageButton(u.c);
        button.setContentDescription("Scroll to bottom");
        button.setImageResource(R.drawable.ps_keyboard_arrow_down);
        button.setColorFilter(u.onAcc);
        button.setBackground(new android.graphics.drawable.InsetDrawable(u.round(u.acc, 20), u.dp(4)));
        button.setVisibility(View.INVISIBLE);
        button.setOnClickListener(v -> jump.run());
        FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(u.dp(48), u.dp(48), Gravity.BOTTOM | Gravity.CENTER_HORIZONTAL);
        lp.bottomMargin = u.dp(8);
        frame.addView(button, lp);
        transcript.addOnLayoutChangeListener((v, l, t, r, b, ol, ot, or, ob) -> update(frame, transcript));
        return frame;
    }

    private static void update(FrameLayout frame, View transcript) {
        frame.getChildAt(1).setVisibility(transcript.canScrollVertically(1) ? View.VISIBLE : View.INVISIBLE);
    }
}
