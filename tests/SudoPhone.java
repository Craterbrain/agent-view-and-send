package app.avs.code;

import java.io.*;
import java.security.GeneralSecurityException;

/** Run the real Android channel implementation on the host JVM against a test AVS daemon. */
public class SudoPhone {
    public static void main(String[] args) throws Exception {
        BufferedReader input = new BufferedReader(new InputStreamReader(System.in));
        SudoChannel channel = new SudoChannel();
        System.out.println(channel.hello());
        String sid = input.readLine(), pin = input.readLine(), identity = input.readLine();
        String key = input.readLine(), signature = input.readLine();
        try {
            channel.verify(sid, "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", identity, key, signature);
            throw new AssertionError("accepted wrong PC");
        } catch (GeneralSecurityException expected) { }
        try {
            channel.verify(sid + "x", pin, identity, key, signature);
            throw new AssertionError("accepted wrong terminal");
        } catch (GeneralSecurityException expected) { }
        channel.verify(sid, pin, identity, key, signature);
        String prompt = input.readLine();
        try {
            channel.prompt((prompt.startsWith("A") ? "B" : "A") + prompt.substring(1));
            throw new AssertionError("accepted altered prompt");
        } catch (GeneralSecurityException expected) { }
        System.out.println(channel.prompt(prompt));
        System.out.println(channel.seal(input.readLine(), "hunter2"));
    }
}
