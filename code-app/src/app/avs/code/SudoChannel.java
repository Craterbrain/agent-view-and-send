package app.avs.code;

import static java.nio.charset.StandardCharsets.UTF_8;

import java.security.*;
import java.security.spec.ECGenParameterSpec;
import java.security.spec.X509EncodedKeySpec;
import java.util.Arrays;
import java.util.Base64;
import javax.crypto.*;
import javax.crypto.spec.GCMParameterSpec;
import javax.crypto.spec.SecretKeySpec;

/** Matches native/src/bin/avs/serve/term.rs. Each connection authenticates fresh ECDH keys with the paired PC's TLS key. */
final class SudoChannel {
    private final KeyPair phone;
    private SecretKeySpec incoming, outgoing;

    SudoChannel() throws GeneralSecurityException {
        KeyPairGenerator gen = KeyPairGenerator.getInstance("EC");
        gen.initialize(new ECGenParameterSpec("secp256r1"));
        phone = gen.generateKeyPair();
    }

    String hello() { return Base64.getEncoder().encodeToString(phone.getPublic().getEncoded()); }

    private static byte[] hmac(byte[] key, byte[] prefix, byte[] info, int index) throws GeneralSecurityException {
        Mac mac = Mac.getInstance("HmacSHA256");
        mac.init(new SecretKeySpec(key, "HmacSHA256"));
        mac.update(prefix);
        mac.update(info);
        return mac.doFinal(new byte[]{(byte) index});
    }

    void verify(String sid, String pin, String identity, String pc, String signature) throws GeneralSecurityException {
        byte[] encoded = Base64.getDecoder().decode(identity);
        byte[] hash = MessageDigest.getInstance("SHA-256").digest(encoded);
        if (!MessageDigest.isEqual(hash, Base64.getUrlDecoder().decode(pin))) throw new SignatureException();
        byte[] transcript = ("AVS sudo v1\n" + sid + "\n" + hello() + "\n" + pc).getBytes(UTF_8);
        KeyFactory ec = KeyFactory.getInstance("EC");
        Signature check = Signature.getInstance("SHA256withECDSA");
        check.initVerify(ec.generatePublic(new X509EncodedKeySpec(encoded)));
        check.update(transcript);
        if (!check.verify(Base64.getDecoder().decode(signature))) throw new SignatureException();

        KeyAgreement dh = KeyAgreement.getInstance("ECDH");
        dh.init(phone.getPrivate());
        dh.doPhase(ec.generatePublic(new X509EncodedKeySpec(Base64.getDecoder().decode(pc))), true);
        // RFC 5869, SHA-256, empty salt, two 32-byte output blocks.
        Mac extract = Mac.getInstance("HmacSHA256");
        extract.init(new SecretKeySpec(new byte[32], "HmacSHA256"));
        byte[] prk = extract.doFinal(dh.generateSecret());
        byte[] first = hmac(prk, new byte[0], transcript, 1);
        incoming = new SecretKeySpec(first, "AES");
        outgoing = new SecretKeySpec(hmac(prk, first, transcript, 2), "AES");
    }

    String prompt(String sealed) throws GeneralSecurityException {
        byte[] packet = Base64.getDecoder().decode(sealed);
        if (packet.length < 28) throw new GeneralSecurityException();
        Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
        cipher.init(Cipher.DECRYPT_MODE, incoming, new GCMParameterSpec(128, packet, 0, 12));
        return new String(cipher.doFinal(packet, 12, packet.length - 12), UTF_8);
    }

    String seal(String rid, String password) throws GeneralSecurityException {
        Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
        byte[] nonce = new byte[12];
        new SecureRandom().nextBytes(nonce);
        cipher.init(Cipher.ENCRYPT_MODE, outgoing, new GCMParameterSpec(128, nonce));
        cipher.updateAAD(rid.getBytes(UTF_8));
        byte[] clear = password.getBytes(UTF_8);
        try {
            byte[] packet = Arrays.copyOf(nonce, 12 + cipher.getOutputSize(clear.length));
            cipher.doFinal(clear, 0, clear.length, packet, 12);
            return Base64.getEncoder().encodeToString(packet);
        } finally { Arrays.fill(clear, (byte) 0); }
    }
}
