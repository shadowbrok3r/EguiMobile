package com.github.egui_mobile;

import android.content.pm.PackageInstaller;
import android.content.pm.PackageInstaller.Failure;
import java.io.File;
import java.io.FileInputStream;
import java.io.IOException;
import java.io.RandomAccessFile;
import java.security.MessageDigest;
import java.util.Arrays;
import java.util.Random;

public final class InstallerTest {
    private static final long JARVIS_BYTES = 335_952_333L;

    private static byte[] sha256(File file) throws Exception {
        MessageDigest hash = MessageDigest.getInstance("SHA-256");
        try (FileInputStream in = new FileInputStream(file)) {
            byte[] chunk = new byte[8192];
            for (int n; (n = in.read(chunk)) != -1;) hash.update(chunk, 0, n);
        }
        return hash.digest();
    }

    private static void success(File apk) throws Exception {
        PackageInstaller store = new PackageInstaller(apk.length(), Failure.NONE);
        ApkInstaller.install(store, apk, store.result);
        assert store.bytes == apk.length() && store.writes > 1;
        assert Arrays.equals(sha256(apk), store.digest.digest()) : "APK data changed or tail lost";
        assert store.committed && store.commitAttempts == 1 && store.abandonments == 0;
        assert store.streamClosed && store.sessionClosed;
        System.out.println(apk.getName() + " passed. " + store.bytes + " bytes, " + store.writes
                + " writes, one reused buffer, SHA-256 matched.");
    }

    private static void failure(File apk, Failure point) throws Exception {
        PackageInstaller store = new PackageInstaller(apk.length(), point);
        try {
            ApkInstaller.install(store, apk, store.result);
            throw new AssertionError(point + " failure swallowed");
        } catch (IOException | IllegalStateException expected) {
            assert store.failureInjected : "did not reach " + point;
            assert !store.committed;
            assert store.commitAttempts == (point == Failure.COMMIT ? 1 : 0);
            assert store.abandonments == (point == Failure.CREATE ? 0 : 1);
            assert store.opened == store.sessionClosed;
            assert store.writing == store.streamClosed;
        }
    }

    public static void main(String[] args) throws Exception {
        assert Runtime.getRuntime().maxMemory() <= 32L * 1024 * 1024;
        File fixture = new File(args[0], "generated.apk");
        // Sparse gaps and an unaligned, nonzero tail catch offset, length and last-write errors.
        try (RandomAccessFile file = new RandomAccessFile(fixture, "rw")) {
            byte[] block = new byte[65537];
            Random random = new Random(41);
            for (long position : new long[] {0, JARVIS_BYTES / 2, JARVIS_BYTES - block.length}) {
                random.nextBytes(block);
                file.seek(position);
                file.write(block);
            }
        }
        assert fixture.length() == JARVIS_BYTES;
        success(fixture);
        for (Failure point : Failure.values()) {
            if (point != Failure.NONE) failure(fixture, point);
        }
        System.out.println("Session cleanup passed at all seven failure points.");
        for (int i = 1; i < args.length; i++) success(new File(args[i]));
    }
}
