package app.avs.code;

import android.graphics.Typeface;
import android.text.SpannableStringBuilder;
import android.text.Spanned;
import android.text.method.LinkMovementMethod;
import android.text.style.BackgroundColorSpan;
import android.text.style.BulletSpan;
import android.text.style.ForegroundColorSpan;
import android.text.style.RelativeSizeSpan;
import android.text.style.StyleSpan;
import android.text.style.TypefaceSpan;
import android.text.style.URLSpan;
import android.view.View;
import android.widget.HorizontalScrollView;
import android.widget.LinearLayout;
import android.widget.TextView;

import java.util.regex.Matcher;
import java.util.regex.Pattern;

/** Markdown as Claude writes it, as native views: paragraphs, headings, lists, quotes, tables as text, fenced code blocks. */
final class Md {
    private static final Pattern INLINE = Pattern.compile("`([^`\n]+)`|\\*\\*([^*\n]+)\\*\\*|(?<![*\\w])\\*([^*\n]+)\\*(?!\\w)|\\[([^\\]\n]+)\\]\\((https?://[^)\\s]+)\\)|(https?://[^\\s)]+)");

    private static final Pattern IMAGE = Pattern.compile("^!\\[([^\\]]*)\\]\\(([^)]+)\\)$");

    static View render(Ui u, String md) {
        return render(u, md, null);
    }

    static View render(Ui u, String md, java.util.function.BiFunction<String, String, View> preview) {
        LinearLayout box = u.column();
        String[] lines = md.replace("\r", "").split("\n", -1);
        SpannableStringBuilder para = new SpannableStringBuilder();
        StringBuilder code = null;
        for (String line : lines) {
            if (code != null) {
                if (line.trim().startsWith("```")) { addCode(u, box, code.toString()); code = null; }
                else code.append(code.length() > 0 ? "\n" : "").append(line);
                continue;
            }
            if (line.trim().startsWith("```")) { flush(u, box, para); para = new SpannableStringBuilder(); code = new StringBuilder(); continue; }
            if (line.trim().isEmpty()) { flush(u, box, para); para = new SpannableStringBuilder(); continue; }
            if (preview != null && line.trim().startsWith("![")) {
                Matcher image = IMAGE.matcher(line.trim());
                if (image.matches()) {
                    View photo = preview.apply(image.group(2), image.group(1));
                    if (photo != null) {
                        flush(u, box, para);
                        para = new SpannableStringBuilder();
                        box.addView(photo, u.margins(-2, -2, 0, 6, 0, 6));
                        continue;
                    }
                }
            }
            if (para.length() > 0) para.append('\n');
            int start = para.length();
            String t = line;
            Matcher h = Pattern.compile("^(#{1,6})\\s+(.*)").matcher(t);
            Matcher li = Pattern.compile("^(\\s*)([-*+]|\\d+[.)])\\s+(.*)").matcher(t);
            if (h.find()) {
                inline(u, para, h.group(2));
                para.setSpan(new StyleSpan(Typeface.BOLD), start, para.length(), Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
                para.setSpan(new RelativeSizeSpan(h.group(1).length() <= 2 ? 1.18f : 1.06f), start, para.length(), Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
            } else if (li.find()) {
                int depth = li.group(1).length() / 2;
                boolean numbered = Character.isDigit(li.group(2).charAt(0));
                if (numbered) para.append(li.group(2)).append(' ');
                inline(u, para, li.group(3));
                if (!numbered) para.setSpan(new BulletSpan(u.dp(10 + depth * 14), u.mute), start, para.length(), Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
            } else if (t.startsWith(">")) {
                inline(u, para, t.replaceFirst("^>\\s?", ""));
                para.setSpan(new ForegroundColorSpan(u.mute), start, para.length(), Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
            } else if (t.trim().startsWith("|")) {
                if (t.replaceAll("[|:\\-\\s]", "").isEmpty()) { if (para.length() > 0) para.delete(para.length() - 1, para.length()); continue; }
                para.append(t.trim().replaceAll("^\\||\\|$", "").replaceAll("\\s*\\|\\s*", "  ·  "));
                para.setSpan(new TypefaceSpan("monospace"), start, para.length(), Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
            } else {
                inline(u, para, t);
            }
        }
        if (code != null) addCode(u, box, code.toString());
        flush(u, box, para);
        return box;
    }

    private static void inline(Ui u, SpannableStringBuilder sb, String s) {
        Matcher m = INLINE.matcher(s);
        int at = 0;
        while (m.find()) {
            sb.append(s, at, m.start());
            int st = sb.length();
            if (m.group(1) != null) {
                sb.append(m.group(1));
                sb.setSpan(new TypefaceSpan("monospace"), st, sb.length(), Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
                sb.setSpan(new BackgroundColorSpan(u.surface2), st, sb.length(), Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
            } else if (m.group(2) != null) {
                sb.append(m.group(2));
                sb.setSpan(new StyleSpan(Typeface.BOLD), st, sb.length(), Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
            } else if (m.group(3) != null) {
                sb.append(m.group(3));
                sb.setSpan(new StyleSpan(Typeface.ITALIC), st, sb.length(), Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
            } else if (m.group(4) != null) {
                sb.append(m.group(4));
                sb.setSpan(new URLSpan(m.group(5)), st, sb.length(), Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
            } else {
                sb.append(m.group(6));
                sb.setSpan(new URLSpan(m.group(6)), st, sb.length(), Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
            }
            at = m.end();
        }
        sb.append(s.substring(at));
    }

    private static void flush(Ui u, LinearLayout box, SpannableStringBuilder para) {
        if (para.length() == 0) return;
        TextView t = u.text(para, 15.5f, u.ink);
        t.setTextIsSelectable(true);
        t.setMovementMethod(LinkMovementMethod.getInstance());
        t.setLinkTextColor(u.acc);
        box.addView(t, u.margins(-1, -2, 0, box.getChildCount() == 0 ? 0 : 8, 0, 0));
    }

    private static void addCode(Ui u, LinearLayout box, String code) {
        HorizontalScrollView sc = new HorizontalScrollView(u.c);
        sc.setBackground(u.round(u.codeBg, 12));
        sc.setHorizontalScrollBarEnabled(false);
        TextView t = u.mono(code, 12.5f);
        t.setPadding(u.dp(12), u.dp(10), u.dp(12), u.dp(10));
        sc.addView(t);
        box.addView(sc, u.margins(-1, -2, 0, box.getChildCount() == 0 ? 0 : 8, 0, 0));
    }
}
