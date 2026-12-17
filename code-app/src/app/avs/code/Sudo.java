package app.avs.code;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.SharedPreferences;
import android.graphics.Typeface;
import android.os.Build;
import android.os.CancellationSignal;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyPermanentlyInvalidatedException;
import android.security.keystore.KeyProperties;
import android.text.InputType;
import android.view.View;
import android.view.WindowManager;
import android.widget.Button;
import android.widget.CheckBox;
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.TextView;
import android.widget.Toast;

import org.json.JSONObject;

import java.nio.charset.StandardCharsets;
import java.security.KeyStore;

import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

/**
 * The sudo password sheet (design §6a). A request arrives on the terminal's connection; the sheet shows which PC, account
 * and command, and sends the password once, only over the encrypted connection to the paired PC. It is never typed into the
 * terminal, kept, logged or put on the clipboard, and the window is secure (no screenshots, no recents preview) while a
 * request is open.
 *
 * Optionally the password is kept on the phone for the fingerprint: encrypted with an AES key in the Android Keystore
 * (hardware-backed) that can only be used after a strong biometric check, each time, and that is wiped when fingerprints
 * are added or removed. Using it still needs the person's fingerprint per request, so nothing is ever sent unattended.
 */
final class Sudo {
    interface Conn { boolean encrypted(); boolean reply(String id, String password); void cancel(String id); }

    private static final String KEY = "avs-sudo", CT = "sudo-ct", IV = "sudo-iv";
    private static final long SAVED_FAILED_MS = 15000;          // asked again this soon after a saved password: it was wrong

    private final Activity a;
    private final Ui u;
    private final SharedPreferences prefs;
    private final Conn conn;
    private final Runnable changed;                              // pending state changed (the status pill)
    private JSONObject pending;                                  // the live request, if any
    private AlertDialog sheet;
    private long savedUsedAt;
    private boolean savedFailed;

    Sudo(Activity a, Ui u, SharedPreferences prefs, Conn conn, Runnable changed) {
        this.a = a; this.u = u; this.prefs = prefs; this.conn = conn; this.changed = changed;
    }

    boolean waiting() { return pending != null; }

    // ---- requests from the PC ----------------------------------------------------------------------------------------------
    void message(JSONObject j) {
        switch (j.optString("t")) {
            case "sudo":
                boolean fresh = pending == null || !pending.optString("id").equals(j.optString("id"));
                if (fresh && savedUsedAt > 0 && System.currentTimeMillis() - savedUsedAt < SAVED_FAILED_MS) savedFailed = true;
                pending = j;
                secure(true);
                if (fresh || sheet == null) show();
                changed.run();
                break;
            case "sudo-done":
                if (pending != null && pending.optString("id").equals(j.optString("id"))) close();
                break;
            case "sudo-result":
                if (!j.optBoolean("ok") && !j.optString("message").isEmpty()) Toast.makeText(a, j.optString("message"), Toast.LENGTH_LONG).show();
                break;
        }
    }

    /** The connection dropped or the screen went away: the PC asks again on reconnect, with an empty field. */
    void reset() { close(); }

    private void close() {
        pending = null;
        if (sheet != null) { sheet.dismiss(); sheet = null; }
        secure(false);
        changed.run();
    }

    private void secure(boolean on) {
        if (on) a.getWindow().addFlags(WindowManager.LayoutParams.FLAG_SECURE);
        else a.getWindow().clearFlags(WindowManager.LayoutParams.FLAG_SECURE);
    }

    // ---- the sheet ---------------------------------------------------------------------------------------------------------
    void show() {
        if (pending == null) return;
        if (sheet != null) { sheet.show(); return; }
        final JSONObject req = pending;
        final String id = req.optString("id");
        LinearLayout box = u.column();
        box.setPadding(u.dp(22), u.dp(6), u.dp(22), 0);
        box.addView(u.text(req.optString("user") + " on " + req.optString("host"), 14, u.mute));
        String cmd = req.optString("command");
        if (!cmd.isEmpty()) {
            TextView c = u.text(cmd, 13.5f, u.ink);
            c.setTypeface(Typeface.MONOSPACE);
            c.setMaxLines(4);
            c.setBackground(u.round(u.surface2, 10));
            c.setPadding(u.dp(10), u.dp(8), u.dp(10), u.dp(8));
            box.addView(c, u.margins(-1, -2, 0, 8, 0, 0));
        }
        final EditText field = new EditText(a);
        field.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_PASSWORD);
        field.setImeOptions(0x1000000 /* IME_FLAG_NO_PERSONALIZED_LEARNING */);
        field.setHint("Password");
        field.setEnabled(conn.encrypted());
        field.setSaveEnabled(false);
        field.setImportantForAutofill(View.IMPORTANT_FOR_AUTOFILL_NO);
        field.setTextColor(u.ink);
        field.setHintTextColor(u.mute);
        field.setLongClickable(false);                              // no copy or paste menu on the password
        field.setTextIsSelectable(false);
        box.addView(field, u.margins(-1, -2, 0, 12, 0, 0));
        final CheckBox save = new CheckBox(a);
        save.setText("Keep it on this phone for my fingerprint");
        save.setTextColor(u.ink);
        boolean bio = biometricsAvailable();
        if (bio && !hasSaved()) box.addView(save, u.margins(-1, -2, 0, 4, 0, 0));
        TextView note = u.text("", 13, u.mute);
        box.addView(note, u.margins(-1, -2, 0, 6, 0, 0));
        if (!conn.encrypted()) note.setText("Cannot verify an encrypted connection to your PC. Update AVS on both devices and pair again if needed.");
        else if (savedFailed && hasSaved()) note.setText("The saved password did not work. Type it, or forget the saved one.");

        AlertDialog.Builder b = new AlertDialog.Builder(a).setTitle("Sudo password needed").setView(box)
            .setPositiveButton("Send", null).setNegativeButton("Cancel sudo", null).setCancelable(true);
        if (hasSaved() && conn.encrypted()) b.setNeutralButton(savedFailed ? "Forget saved" : "Fingerprint", null);
        sheet = b.create();
        sheet.getWindow().addFlags(WindowManager.LayoutParams.FLAG_SECURE);
        sheet.setOnCancelListener(d -> { sheet = null; changed.run(); });   // Back: later; the request stays open
        sheet.setOnShowListener(d -> {
            Button send = sheet.getButton(AlertDialog.BUTTON_POSITIVE);
            send.setEnabled(conn.encrypted());
            send.setOnClickListener(v -> {
                String pw = field.getText().toString();
                field.setText("");                                      // cleared at once
                if (pw.isEmpty()) return;
                if (save.isChecked() && save.getParent() != null) saveThenSend(id, pw);
                else send(id, pw, false);
            });
            sheet.getButton(AlertDialog.BUTTON_NEGATIVE).setOnClickListener(v -> { field.setText(""); conn.cancel(id); close(); });
            Button n = sheet.getButton(AlertDialog.BUTTON_NEUTRAL);
            if (n != null) n.setOnClickListener(v -> {
                if (savedFailed) { forget(); savedFailed = false; n.setVisibility(View.GONE); note.setText(""); }
                else unlockThenSend(id);
            });
            if (hasSaved() && !savedFailed && conn.encrypted()) unlockThenSend(id);   // the fingerprint is the confirmation
            else field.requestFocus();
        });
        sheet.show();
    }

    private void send(String id, String pw, boolean fromSaved) {
        if (!conn.reply(id, pw)) { Toast.makeText(a, "Not sent: not connected over the encrypted connection.", Toast.LENGTH_LONG).show(); return; }
        savedUsedAt = fromSaved ? System.currentTimeMillis() : 0;
        if (!fromSaved) savedFailed = false;
        if (sheet != null) { sheet.dismiss(); sheet = null; }
        changed.run();
    }

    // ---- the fingerprint vault ---------------------------------------------------------------------------------------------
    static boolean biometricsAvailable(Activity a) {
        if (Build.VERSION.SDK_INT < 28) return false;
        if (Build.VERSION.SDK_INT >= 30) {
            android.hardware.biometrics.BiometricManager m = a.getSystemService(android.hardware.biometrics.BiometricManager.class);
            return m != null && m.canAuthenticate(android.hardware.biometrics.BiometricManager.Authenticators.BIOMETRIC_STRONG)
                == android.hardware.biometrics.BiometricManager.BIOMETRIC_SUCCESS;
        }
        return a.getPackageManager().hasSystemFeature(android.content.pm.PackageManager.FEATURE_FINGERPRINT);
    }

    private boolean biometricsAvailable() { return biometricsAvailable(a); }

    boolean hasSaved() { return !prefs.getString(CT, "").isEmpty(); }

    void forget() {
        prefs.edit().remove(CT).remove(IV).apply();
        try { KeyStore ks = KeyStore.getInstance("AndroidKeyStore"); ks.load(null); ks.deleteEntry(KEY); } catch (Exception ignored) { }
    }

    private SecretKey key(boolean create) throws Exception {
        KeyStore ks = KeyStore.getInstance("AndroidKeyStore");
        ks.load(null);
        if (ks.containsAlias(KEY)) return (SecretKey) ks.getKey(KEY, null);
        if (!create) return null;
        KeyGenParameterSpec.Builder s = new KeyGenParameterSpec.Builder(KEY, KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM).setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256).setUserAuthenticationRequired(true).setInvalidatedByBiometricEnrollment(true);
        if (Build.VERSION.SDK_INT >= 30) s.setUserAuthenticationParameters(0, KeyProperties.AUTH_BIOMETRIC_STRONG);  // every use
        KeyGenerator g = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore");
        g.init(s.build());
        return g.generateKey();
    }

    private interface WithCipher { void run(Cipher c) throws Exception; }

    private void authenticate(Cipher c, String subtitle, WithCipher ok, Runnable failed) {
        android.hardware.biometrics.BiometricPrompt p = new android.hardware.biometrics.BiometricPrompt.Builder(a)
            .setTitle("Sudo password").setSubtitle(subtitle)
            .setNegativeButton("Type it instead", a.getMainExecutor(), (d, w) -> failed.run()).build();
        p.authenticate(new android.hardware.biometrics.BiometricPrompt.CryptoObject(c), new CancellationSignal(), a.getMainExecutor(),
            new android.hardware.biometrics.BiometricPrompt.AuthenticationCallback() {
                @Override public void onAuthenticationSucceeded(android.hardware.biometrics.BiometricPrompt.AuthenticationResult r) {
                    try { ok.run(r.getCryptoObject().getCipher()); } catch (Exception e) { failed.run(); }
                }
                @Override public void onAuthenticationError(int code, CharSequence msg) { failed.run(); }
            });
    }

    private void saveThenSend(String id, String pw) {
        if (Build.VERSION.SDK_INT < 28) { send(id, pw, false); return; }
        try {
            Cipher c = Cipher.getInstance("AES/GCM/NoPadding");
            c.init(Cipher.ENCRYPT_MODE, key(true));
            authenticate(c, "Touch the sensor to keep the password on this phone", done -> {
                byte[] ct = done.doFinal(pw.getBytes(StandardCharsets.UTF_8));
                prefs.edit().putString(CT, b64(ct)).putString(IV, b64(done.getIV())).apply();
                send(id, pw, false);
            }, () -> { Toast.makeText(a, "Not kept on the phone.", Toast.LENGTH_SHORT).show(); send(id, pw, false); });
        } catch (Exception e) {
            forget();
            send(id, pw, false);
        }
    }

    private void unlockThenSend(String id) {
        if (Build.VERSION.SDK_INT < 28) return;
        try {
            SecretKey k = key(false);
            if (k == null) { forget(); return; }
            Cipher c = Cipher.getInstance("AES/GCM/NoPadding");
            c.init(Cipher.DECRYPT_MODE, k, new GCMParameterSpec(128, unb64(prefs.getString(IV, ""))));
            authenticate(c, "Touch the sensor to send the saved password", done -> {
                byte[] pw = done.doFinal(unb64(prefs.getString(CT, "")));
                String s = new String(pw, StandardCharsets.UTF_8);
                java.util.Arrays.fill(pw, (byte) 0);
                if (pending != null && pending.optString("id").equals(id)) send(id, s, true);
            }, () -> { });
        } catch (KeyPermanentlyInvalidatedException e) {
            forget();
            Toast.makeText(a, "Fingerprints changed on this phone, so the saved password was wiped. Type it again.", Toast.LENGTH_LONG).show();
        } catch (Exception e) {
            Toast.makeText(a, "The saved password could not be used.", Toast.LENGTH_SHORT).show();
        }
    }

    private static String b64(byte[] b) { return android.util.Base64.encodeToString(b, android.util.Base64.NO_WRAP); }
    private static byte[] unb64(String s) { return android.util.Base64.decode(s, android.util.Base64.NO_WRAP); }
}
