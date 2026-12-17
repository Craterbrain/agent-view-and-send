package app.avs.code;

import java.io.*;
import java.net.URL;
import java.security.MessageDigest;
import java.security.cert.*;
import java.util.Base64;
import javax.net.ssl.*;

/** Run AVS Code's Ws client and the phone's chunked upload pattern against the isolated Rust listener. */
public class NativePhone {
    public static void main(String[] args) throws Exception {
        BufferedReader in = new BufferedReader(new InputStreamReader(System.in));
        String cookie = "avs=" + in.readLine();
        byte[] pin = Base64.getUrlDecoder().decode(in.readLine());
        X509TrustManager trust = new X509TrustManager() {
            public void checkClientTrusted(X509Certificate[] c, String a) throws CertificateException {
                throw new CertificateException();
            }
            public void checkServerTrusted(X509Certificate[] c, String a) throws CertificateException {
                try {
                    byte[] got = MessageDigest.getInstance("SHA-256").digest(c[0].getPublicKey().getEncoded());
                    if (!MessageDigest.isEqual(pin, got)) throw new CertificateException("wrong key");
                } catch (java.security.NoSuchAlgorithmException e) {
                    throw new CertificateException(e);
                }
            }
            public X509Certificate[] getAcceptedIssuers() { return new X509Certificate[0]; }
        };
        SSLContext ctx = SSLContext.getInstance("TLS");
        ctx.init(null, new TrustManager[]{trust}, null);
        Ws socket = new Ws(args[0], "/cc-ws", cookie, 5000, ctx.getSocketFactory());
        try {
            if (!socket.read().toString().contains("\"hello\"")) throw new AssertionError("no hello");
        } finally {
            socket.close();
        }
        HttpsURLConnection c = (HttpsURLConnection)new URL(args[0] + "/api/cc/upload").openConnection();
        c.setSSLSocketFactory(ctx.getSocketFactory());
        c.setHostnameVerifier((name, session) -> true); // paired SPKI verified by the trust manager
        c.setRequestProperty("Cookie", cookie);
        c.setRequestProperty("Content-Type", "multipart/form-data; boundary=probe");
        c.setDoOutput(true);
        c.setChunkedStreamingMode(65536);
        try (OutputStream out = c.getOutputStream()) {
            out.write(("--probe\r\nContent-Disposition: form-data; name=\"files\"; filename=\"phone.bin\"\r\n"
                    + "Content-Type: application/octet-stream\r\n\r\n").getBytes());
            out.write(new byte[200000]);
            out.write("\r\n--probe--\r\n".getBytes());
        }
        if (c.getResponseCode() != 200) throw new AssertionError("upload failed");
        c.disconnect();
    }
}
