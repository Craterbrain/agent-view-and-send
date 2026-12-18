package app.avs;

import android.app.Activity;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.Typeface;
import android.graphics.pdf.PdfRenderer;
import android.net.Uri;
import android.os.ParcelFileDescriptor;
import android.view.Gravity;
import android.view.View;
import android.webkit.CookieManager;
import android.webkit.JavascriptInterface;
import android.webkit.WebResourceRequest;
import android.webkit.WebResourceResponse;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;

import org.json.JSONObject;

import java.io.ByteArrayInputStream;
import java.io.File;
import java.io.FileOutputStream;
import java.nio.charset.StandardCharsets;
import java.util.Locale;

/**
 * View: what the agent shows, in native views. A web page or a Markdown reader runs in a WebView, inside a small host page
 * that speaks the reader's messages (title and position for the bar, the contents drawer, comments) as AVS's web app did;
 * an image, a PDF or a text file is drawn natively. Everything is fetched through the PageCache, so a page still opens from
 * the phone's copy when the PC is out of reach or has dropped it.
 */
final class ViewPane {
    interface Host {
        void page(String title, String pos, boolean nav);           // what the bar shows
        void offline(boolean savedCopy);                            // a saved copy is on screen (the PC did not have it)
    }

    private final Activity a;
    private final Ui u;
    private final PageCache cache;
    private final Host host;
    final FrameLayout root;
    private final TextView empty;
    private WebView web;
    private String base = "", token = "";
    private long shownRev = -1;
    private String curFile = "";                                     // a live reader's page and scroll position, to come back to
    private int curY;
    private volatile boolean usedSaved;

    ViewPane(Activity a, Ui u, PageCache cache, Host host) {
        this.a = a; this.u = u; this.cache = cache; this.host = host;
        root = new FrameLayout(a);
        empty = u.text("When your agent shows you something, it appears here.", 15, u.mute);
        empty.setGravity(Gravity.CENTER);
        empty.setPadding(u.dp(32), 0, u.dp(32), 0);
        root.addView(empty, new FrameLayout.LayoutParams(-1, -1));
    }

    String cookie() { return "avs=" + token; }

    /** Shows view state `v` (from /api/state) from the PC at `base`; again only when it changed, unless force. */
    void show(JSONObject v, String base, String token, boolean force) {
        long rev = v.optLong("rev");
        if (!force && rev == shownRev && base.equals(this.base) && token.equals(this.token)) return;
        boolean sameLive = v.optBoolean("live") && rev != shownRev && shownRev != -1;
        this.base = base; this.token = token;
        shownRev = rev;
        if (!sameLive) { curFile = ""; curY = 0; }
        usedSaved = false;
        host.offline(false);
        String src = v.optString("kind").equals("url") ? v.optString("url") : v.optString("src");
        String title = v.optString("title");
        host.page(title.isEmpty() ? (src.isEmpty() ? "View" : "Page from the agent") : title, "", false);
        clear();
        if (src.isEmpty()) { empty.setVisibility(View.VISIBLE); return; }
        empty.setVisibility(View.GONE);
        String url = src.startsWith("http") ? src : base + src;
        String path = Uri.parse(url).getPath() == null ? "" : Uri.parse(url).getPath().toLowerCase(Locale.ROOT);
        if (v.optString("kind").equals("file") && path.matches(".*\\.(png|jpe?g|gif|webp|bmp|heic)$")) image(url);
        else if (v.optString("kind").equals("file") && path.endsWith(".pdf")) pdf(url);
        else if (v.optString("kind").equals("file") && path.matches(".*\\.(txt|log|csv|json|ya?ml|toml|ini|conf|sh|py|kt|java|c|h|rs|go|js|ts)$")) text(url);
        else page(url, v.optBoolean("live"));
    }

    private void clear() {
        if (web != null) { root.removeView(web); web.destroy(); web = null; }
        for (int i = root.getChildCount() - 1; i >= 0; i--) if (root.getChildAt(i) != empty) root.removeViewAt(i);
    }

    void destroy() { clear(); }

    // ---- web pages and the Markdown reader ---------------------------------------------------------------------------------
    private void page(String url, boolean live) {
        if (live && !curFile.isEmpty()) url = url.substring(0, url.lastIndexOf('/') + 1) + curFile + (curY > 0 ? "#avsy=" + curY : "");
        web = new WebView(a);
        WebSettings s = web.getSettings();
        s.setJavaScriptEnabled(true);
        s.setDomStorageEnabled(true);
        s.setAllowFileAccess(false);
        web.setBackgroundColor(u.bg);
        CookieManager.getInstance().setCookie(base, cookie());           // the host page asks the PC for comments as the app
        web.addJavascriptInterface(new Bridge(), "AVSView");
        final String pcBase = base;
        web.setWebViewClient(new WebViewClient() {
            @Override public WebResourceResponse shouldInterceptRequest(WebView v, WebResourceRequest r) {
                String to = r.getUrl().toString();
                if (!"GET".equals(r.getMethod()) || PageCache.key(to) == null || !to.startsWith(pcBase)) return null;
                PageCache.Page p = cache.get(to, cookie());
                if (p == null) return null;
                if (p.saved && !usedSaved) { usedSaved = true; a.runOnUiThread(() -> host.offline(true)); }
                String type = p.type, charset = null;
                int semi = type.indexOf(';');
                if (semi >= 0) {
                    int cs = type.toLowerCase(Locale.ROOT).indexOf("charset=");
                    if (cs >= 0) charset = type.substring(cs + 8).trim();
                    type = type.substring(0, semi).trim();
                }
                return new WebResourceResponse(type, charset, new ByteArrayInputStream(p.body));
            }

            @Override public boolean shouldOverrideUrlLoading(WebView v, WebResourceRequest r) {
                if (r.isForMainFrame() && !r.getUrl().toString().startsWith(pcBase)) {
                    a.startActivity(new android.content.Intent(android.content.Intent.ACTION_VIEW, r.getUrl()));
                    return true;
                }
                return false;
            }
        });
        root.addView(web, new FrameLayout.LayoutParams(-1, -1));
        if (!url.startsWith(base)) { web.loadUrl(url); return; }          // a web address the agent showed: as it is
        String hostPage = "<!doctype html><html><head><meta name=viewport content='width=device-width,initial-scale=1'>"
            + "<style>html,body{margin:0;height:100%;background:" + css(u.bg) + "}iframe{border:0;width:100%;height:100%;display:block;background:#fff}</style></head>"
            + "<body><iframe id=f sandbox='allow-scripts allow-forms allow-popups allow-downloads allow-modals' src='" + url.replace("'", "%27") + "'></iframe><script>"
            + "const f=document.getElementById('f');"
            + "addEventListener('message',e=>{const m=e.data;if(e.source!==f.contentWindow||!m)return;"
            + " if(m.avs==='scroll'){AVSView.scroll(m.file||'',m.y|0);return}"
            + " if(m.avs==='page'){AVSView.page(m.title||'',m.pos?String(m.pos):'',String(m.count||''),!!m.nav,m.file||'');return}"
            + " if(m.avs==='comments?'){fetch('/api/comments?page='+encodeURIComponent(m.page),{cache:'no-store'}).then(r=>r.ok?r.json():{})"
            + "  .then(d=>f.contentWindow&&f.contentWindow.postMessage({avs:'comments',data:d},'*')).catch(()=>{});return}"
            + " if(m.avs==='comment'){const reply=o=>f.contentWindow&&f.contentWindow.postMessage({avs:'commented',item:m.item,...o},'*');"
            + "  fetch('/api/comments',{method:'PUT',headers:{'Content-Type':'application/json'},body:JSON.stringify({page:m.page,src:m.src,title:m.title,item:m.item,text:m.text})})"
            + "  .then(async r=>reply(r.ok?{ok:true}:{ok:false,error:await r.text()})).catch(()=>reply({ok:false,error:'could not reach the PC'}));return}});"
            + "window.avsToggle=()=>f.contentWindow&&f.contentWindow.postMessage({avs:'toggle'},'*');"
            + "</script></body></html>";
        web.loadDataWithBaseURL(base + "/", hostPage, "text/html", "utf-8", null);
    }

    private static String css(int c) { return String.format("#%06x", c & 0xffffff); }

    /** The reader's contents drawer (the bar's menu button). */
    void toggleContents() { if (web != null) web.evaluateJavascript("window.avsToggle&&avsToggle()", null); }

    /** Back inside the page first; false when there is nothing to go back to. */
    boolean back() {
        if (web != null && web.canGoBack()) { web.goBack(); return true; }
        return false;
    }

    private final class Bridge {
        @JavascriptInterface public void page(String title, String pos, String count, boolean nav, String file) {
            a.runOnUiThread(() -> {
                curFile = file; curY = 0;
                String p = !pos.isEmpty() && count.matches("\\d+") && Integer.parseInt(count) > 1 ? pos + " / " + count : "";
                host.page(title, p, nav);
            });
        }
        @JavascriptInterface public void scroll(String file, int y) { a.runOnUiThread(() -> { curFile = file; curY = y; }); }
    }

    // ---- an image, a PDF, a text file: native -----------------------------------------------------------------------------
    private interface Got { void with(PageCache.Page p); }

    private void fetch(String url, Got then) {
        TextView wait = u.text("Loading…", 14, u.mute);
        wait.setGravity(Gravity.CENTER);
        root.addView(wait, new FrameLayout.LayoutParams(-1, -1));
        final long rev = shownRev;
        new Thread(() -> {
            PageCache.Page p = cache.get(url, cookie());
            a.runOnUiThread(() -> {
                if (rev != shownRev) return;                                   // something else is on screen by now
                root.removeView(wait);
                if (p == null) { root.addView(note("The PC does not have this any more, and there is no saved copy on the phone.")); return; }
                if (p.saved) host.offline(true);
                then.with(p);
            });
        }).start();
    }

    private View note(String s) {
        TextView t = u.text(s, 15, u.mute);
        t.setGravity(Gravity.CENTER);
        t.setPadding(u.dp(32), 0, u.dp(32), 0);
        t.setLayoutParams(new FrameLayout.LayoutParams(-1, -1));
        return t;
    }

    private void image(String url) {
        fetch(url, p -> {
            int want = Math.max(a.getResources().getDisplayMetrics().widthPixels, 1080) * 2;   // room to zoom in
            Bitmap b = BitmapFactory.decodeByteArray(p.body, 0, p.body.length, sample(p.body, want));
            if (b == null) { root.addView(note("This image could not be shown.")); return; }
            ZoomImage iv = new ZoomImage(a);
            iv.setImageBitmap(b);
            iv.setBackgroundColor(u.bg);
            root.addView(iv, new FrameLayout.LayoutParams(-1, -1));
        });
    }

    static BitmapFactory.Options sample(byte[] data, int want) {
        BitmapFactory.Options b = new BitmapFactory.Options();
        b.inJustDecodeBounds = true;
        BitmapFactory.decodeByteArray(data, 0, data.length, b);
        BitmapFactory.Options o = new BitmapFactory.Options();
        o.inSampleSize = 1;
        while (Math.max(b.outWidth, b.outHeight) / (o.inSampleSize * 2) >= want) o.inSampleSize *= 2;
        return o;
    }

    private void pdf(String url) {
        fetch(url, p -> {
            try {
                File f = new File(a.getCacheDir(), "view.pdf");
                try (FileOutputStream o = new FileOutputStream(f)) { o.write(p.body); }
                PdfRenderer r = new PdfRenderer(ParcelFileDescriptor.open(f, ParcelFileDescriptor.MODE_READ_ONLY));
                LinearLayout pages = u.column();
                pages.setBackgroundColor(u.bg);
                int w = a.getResources().getDisplayMetrics().widthPixels;
                int n = Math.min(r.getPageCount(), 80);
                for (int i = 0; i < n; i++) {
                    try (PdfRenderer.Page pg = r.openPage(i)) {
                        int h = Math.round((float) w * pg.getHeight() / pg.getWidth());
                        Bitmap bm = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
                        bm.eraseColor(0xffffffff);
                        pg.render(bm, null, null, PdfRenderer.Page.RENDER_MODE_FOR_DISPLAY);
                        ImageView iv = new ImageView(a);
                        iv.setImageBitmap(bm);
                        iv.setAdjustViewBounds(true);
                        pages.addView(iv, u.margins(-1, -2, 0, 0, 0, 8));
                    }
                }
                if (r.getPageCount() > n) pages.addView(u.text("Showing the first " + n + " of " + r.getPageCount() + " pages. Open it in another app for the rest.", 13, u.mute));
                r.close();
                host.page(null, r.getPageCount() > 1 ? r.getPageCount() + " pages" : "", false);
                ScrollView sv = new ScrollView(a);
                sv.addView(pages);
                root.addView(sv, new FrameLayout.LayoutParams(-1, -1));
            } catch (Exception e) {
                root.addView(note("This PDF could not be shown: " + e.getMessage()));
            }
        });
    }

    private void text(String url) {
        fetch(url, p -> {
            int n = Math.min(p.body.length, 2 << 20);
            TextView t = u.text(new String(p.body, 0, n, StandardCharsets.UTF_8) + (p.body.length > n ? "\n\n… (cut at 2 MB)" : ""), 13, u.ink);
            t.setTypeface(Typeface.MONOSPACE);
            t.setTextIsSelectable(true);
            t.setPadding(u.dp(14), u.dp(12), u.dp(14), u.dp(24));
            ScrollView sv = new ScrollView(a);
            sv.setBackgroundColor(u.bg);
            sv.addView(t);
            root.addView(sv, new FrameLayout.LayoutParams(-1, -1));
        });
    }
}
