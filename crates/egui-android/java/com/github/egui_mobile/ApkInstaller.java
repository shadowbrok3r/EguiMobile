package com.github.egui_mobile;

import android.content.IntentSender;
import android.content.pm.PackageInstaller;
import java.io.File;
import java.io.FileInputStream;
import java.io.IOException;
import java.io.OutputStream;

/** Stages one verified APK on a worker thread, with bounded memory even for large updates. */
final class ApkInstaller {
    private ApkInstaller() {}

    static void install(PackageInstaller installer, File apk, IntentSender result) throws IOException {
        try (FileInputStream input = new FileInputStream(apk)) {
            long length = input.getChannel().size();
            if (length <= 0) throw new IOException("Empty APK");
            PackageInstaller.SessionParams params =
                    new PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL);
            params.setSize(length);
            int id = installer.createSession(params);
            boolean committed = false;
            try (PackageInstaller.Session session = installer.openSession(id)) {
                try (OutputStream out = session.openWrite("base.apk", 0, length)) {
                    byte[] buffer = new byte[64 * 1024];
                    long copied = 0;
                    int count;
                    while ((count = input.read(buffer)) != -1) {
                        copied += count;
                        if (copied > length) throw new IOException("APK grew during install");
                        out.write(buffer, 0, count);
                    }
                    if (copied != length) throw new IOException("Incomplete APK");
                    session.fsync(out);
                }
                // Android requires all writers to be closed before commit.
                session.commit(result);
                committed = true;
            } catch (IOException | RuntimeException | Error failure) {
                if (!committed) {
                    try {
                        installer.abandonSession(id);
                    } catch (RuntimeException cleanup) {
                        failure.addSuppressed(cleanup);
                    }
                }
                throw failure;
            }
        }
    }
}
