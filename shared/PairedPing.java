package app.avs.shared;

import java.net.HttpURLConnection;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.util.Base64;
import java.util.UUID;
import javax.crypto.Mac;
import javax.crypto.spec.SecretKeySpec;

/** Authenticate discovery in both directions without giving a candidate address the pairing token. */
public final class PairedPing {
    private static String proof(String token, String message) throws Exception {
        Mac mac = Mac.getInstance("HmacSHA256");
        mac.init(new SecretKeySpec(token.getBytes(StandardCharsets.UTF_8), "HmacSHA256"));
        return Base64.getUrlEncoder().withoutPadding().encodeToString(mac.doFinal(message.getBytes(StandardCharsets.UTF_8)));
    }

    // Prefix is local storage metadata. The pairing seed must never be sent as a cookie.
    public static String access(String credential) {
        return accessAt(credential, System.currentTimeMillis() / 86400000L);
    }

    public static String accessAt(String credential, long day) {
        if (!credential.startsWith("seed:")) return credential;
        try { return proof(credential.substring(5), "avs/access/v1/" + day); }
        catch (Exception e) { throw new IllegalStateException("Unable to derive access key", e); }
    }

    public static boolean check(HttpURLConnection c, String token, int ms) {
        try {
            if (token.isEmpty()) return false;
            c.setInstanceFollowRedirects(false);
            c.setUseCaches(false);
            c.setConnectTimeout(ms);
            c.setReadTimeout(ms);
            String nonce = System.currentTimeMillis() / 1000 + "." + UUID.randomUUID();
            String challenge = c.getURL().getAuthority() + "/" + nonce;
            c.setRequestProperty("X-AVS-Ping", nonce + "." + proof(token, "ping/" + challenge));
            if (c.getResponseCode() != 200) return false;
            String reply = c.getHeaderField("X-AVS-Pong");
            return reply != null && MessageDigest.isEqual(proof(token, "pong/" + challenge).getBytes(StandardCharsets.US_ASCII),
                                                          reply.getBytes(StandardCharsets.US_ASCII));
        } catch (Exception e) { return false; }
        finally { c.disconnect(); }
    }
}
