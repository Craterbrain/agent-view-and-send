package app.avs.code;

import java.io.BufferedInputStream;
import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.security.SecureRandom;

import javax.net.ssl.SSLSocket;
import javax.net.ssl.SSLSocketFactory;

/**
 * A small WebSocket client (RFC 6455): ws:// on the home network, wss:// through the tunnel. Android has none built in and
 * AVS Code takes no libraries. Blocking: read() returns the next message (byte[] for binary, String for text); sends may
 * come from any thread. Pings are answered inside read().
 */
final class Ws {
    private final Socket socket;
    private final DataInputStream in;
    private final OutputStream out;
    private final SecureRandom random = new SecureRandom();
    private volatile boolean closed;

    /** pinned: a factory that accepts only the paired PC's key (then the host name is not checked), or null. */
    Ws(String httpBase, String path, String cookie, int timeoutMs, SSLSocketFactory pinned) throws IOException {
        URI u = URI.create(httpBase);
        boolean tls = "https".equals(u.getScheme());
        int port = u.getPort() > 0 ? u.getPort() : tls ? 443 : 80;
        Socket s;
        if (tls) {
            SSLSocket ss = (SSLSocket) (pinned != null ? pinned : SSLSocketFactory.getDefault()).createSocket();
            ss.connect(new InetSocketAddress(u.getHost(), port), timeoutMs);
            javax.net.ssl.SSLParameters p = ss.getSSLParameters();
            if (pinned == null) p.setEndpointIdentificationAlgorithm("HTTPS");   // check the certificate is for this host
            if (android.os.Build.VERSION.SDK_INT >= 24) p.setServerNames(java.util.Collections.singletonList(new javax.net.ssl.SNIHostName(u.getHost())));
            ss.setSSLParameters(p);
            ss.startHandshake();
            s = ss;
        } else {
            s = new Socket();
            s.connect(new InetSocketAddress(u.getHost(), port), timeoutMs);
        }
        s.setTcpNoDelay(true);
        s.setSoTimeout(timeoutMs);
        socket = s;
        out = s.getOutputStream();
        in = new DataInputStream(new BufferedInputStream(s.getInputStream(), 1 << 16));
        byte[] k = new byte[16];
        random.nextBytes(k);
        String key = android.util.Base64.encodeToString(k, android.util.Base64.NO_WRAP);
        String host = u.getHost() + (u.getPort() > 0 ? ":" + u.getPort() : "");
        String req = "GET " + path + " HTTP/1.1\r\nHost: " + host + "\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
            + "Sec-WebSocket-Key: " + key + "\r\nSec-WebSocket-Version: 13\r\nCookie: " + cookie + "\r\n\r\n";
        out.write(req.getBytes(StandardCharsets.ISO_8859_1));
        out.flush();
        String status = line(in);
        String h;
        String accept = "";
        while (!(h = line(in)).isEmpty()) {
            int c = h.indexOf(':');
            if (c > 0 && h.substring(0, c).trim().equalsIgnoreCase("Sec-WebSocket-Accept")) accept = h.substring(c + 1).trim();
        }
        if (!status.contains(" 101")) { close(); throw new IOException("The PC refused the terminal (" + status.trim() + ")"); }
        try {
            java.security.MessageDigest sha = java.security.MessageDigest.getInstance("SHA-1");
            String want = android.util.Base64.encodeToString(sha.digest((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").getBytes(StandardCharsets.ISO_8859_1)), android.util.Base64.NO_WRAP);
            if (!want.equals(accept)) { close(); throw new IOException("Bad WebSocket answer"); }
        } catch (java.security.NoSuchAlgorithmException e) { throw new IOException(e); }
    }

    private static String line(InputStream in) throws IOException {
        StringBuilder b = new StringBuilder();
        int c;
        while ((c = in.read()) != -1) {
            if (c == '\n') break;
            if (c != '\r') b.append((char) c);
            if (b.length() > 8192) throw new IOException("Header too long");
        }
        if (c == -1 && b.length() == 0) throw new IOException("Connection closed");
        return b.toString();
    }

    void setTimeout(int ms) throws IOException { socket.setSoTimeout(ms); }

    /** The next message: byte[] (binary) or String (text). Throws on close or error. */
    Object read() throws IOException {
        ByteArrayOutputStream msg = null;
        int msgOp = 0;
        while (true) {
            int b0 = in.readUnsignedByte(), b1 = in.readUnsignedByte();
            boolean fin = (b0 & 0x80) != 0;
            int op = b0 & 0x0f;
            long len = b1 & 0x7f;
            if (len == 126) len = in.readUnsignedShort();
            else if (len == 127) len = in.readLong();
            if (len < 0 || len > (64L << 20)) throw new IOException("Frame too large");
            byte[] mask = null;
            if ((b1 & 0x80) != 0) { mask = new byte[4]; in.readFully(mask); }
            byte[] p = new byte[(int) len];
            in.readFully(p);
            if (mask != null) for (int i = 0; i < p.length; i++) p[i] ^= mask[i & 3];
            if (op == 8) { closed = true; try { send(8, new byte[0]); } catch (IOException ignored) { } throw new IOException("Closed by the PC" + (p.length >= 2 ? " (" + (((p[0] & 0xff) << 8) | (p[1] & 0xff)) + ")" : "")); }
            if (op == 9) { send(10, p); continue; }
            if (op == 10) continue;
            if (op == 1 || op == 2) { msgOp = op; msg = new ByteArrayOutputStream(p.length); }
            if (msg == null) continue;                                       // a stray continuation
            msg.write(p, 0, p.length);
            if (fin) {
                byte[] all = msg.toByteArray();
                return msgOp == 1 ? new String(all, StandardCharsets.UTF_8) : all;
            }
        }
    }

    void sendText(String s) throws IOException { send(1, s.getBytes(StandardCharsets.UTF_8)); }

    void sendBinary(byte[] b) throws IOException { send(2, b); }

    private synchronized void send(int op, byte[] p) throws IOException {
        if (closed && op != 8) throw new IOException("Closed");
        int n = p.length;
        byte[] head = new byte[14];
        int h = 0;
        head[h++] = (byte) (0x80 | op);
        if (n < 126) head[h++] = (byte) (0x80 | n);
        else if (n < 65536) { head[h++] = (byte) (0x80 | 126); head[h++] = (byte) (n >> 8); head[h++] = (byte) n; }
        else { head[h++] = (byte) (0x80 | 127); for (int i = 7; i >= 0; i--) head[h++] = (byte) ((long) n >> (8 * i)); }
        byte[] mask = new byte[4];
        random.nextBytes(mask);
        System.arraycopy(mask, 0, head, h, 4);
        h += 4;
        byte[] body = new byte[n];
        for (int i = 0; i < n; i++) body[i] = (byte) (p[i] ^ mask[i & 3]);
        out.write(head, 0, h);
        out.write(body);
        out.flush();
    }

    void close() {
        if (!closed) { closed = true; try { send(8, new byte[]{3, (byte) 0xe8}); } catch (IOException ignored) { } }
        try { socket.close(); } catch (IOException ignored) { }
    }
}
