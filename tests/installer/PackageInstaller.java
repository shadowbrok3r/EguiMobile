package android.content.pm;

import android.content.IntentSender;
import java.io.Closeable;
import java.io.IOException;
import java.io.OutputStream;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;

/** Host stand-in. Keep a digest and a reference to the first write buffer, never the APK. */
public final class PackageInstaller {
    public enum Failure { NONE, CREATE, OPEN, OPEN_WRITE, WRITE, FSYNC, CLOSE_WRITE, COMMIT }

    private static final int ID = 5501;
    private final Failure failure;
    private final long size;
    public final IntentSender result = new IntentSender();
    public final MessageDigest digest;
    public long bytes;
    public int writes;
    public int commitAttempts;
    public int abandonments;
    public boolean committed, failureInjected;
    public boolean opened, sessionClosed, writing, streamClosed;
    private boolean created, synced;
    private byte[] firstBuffer;

    public PackageInstaller(long size, Failure failure) throws NoSuchAlgorithmException {
        this.size = size;
        this.failure = failure;
        digest = MessageDigest.getInstance("SHA-256");
    }

    private void failAt(Failure point) throws IOException {
        if (failure == point) {
            failureInjected = true;
            throw new IOException("simulated " + point);
        }
    }

    public static final class SessionParams {
        public static final int MODE_FULL_INSTALL = 1;
        private long size = -1;
        public SessionParams(int mode) { assert mode == MODE_FULL_INSTALL; }
        public void setSize(long bytes) { size = bytes; }
    }

    public int createSession(SessionParams params) throws IOException {
        assert !created && params.size == size;
        failAt(Failure.CREATE);
        created = true;
        return ID;
    }

    public Session openSession(int id) throws IOException {
        assert id == ID && created && !opened;
        failAt(Failure.OPEN);
        opened = true;
        return new Session();
    }

    public void abandonSession(int id) {
        assert created && id == ID && !committed;
        abandonments++;
    }

    public final class Session implements Closeable {
        private final OutputStream sink = new OutputStream() {
            @Override public void write(int value) {
                throw new AssertionError("expected block writes");
            }

            @Override public void write(byte[] data, int start, int count) throws IOException {
                assert writing && !streamClosed && !sessionClosed && !synced;
                assert count > 0 && bytes + count <= size;
                if (firstBuffer == null) firstBuffer = data;
                assert firstBuffer == data : "installer allocated another write buffer";
                if (writes > 0) failAt(Failure.WRITE);
                digest.update(data, start, count);
                bytes += count;
                writes++;
            }

            @Override public void close() throws IOException {
                streamClosed = true;
                failAt(Failure.CLOSE_WRITE);
            }
        };

        public OutputStream openWrite(String name, long offset, long length) throws IOException {
            assert !sessionClosed && !writing;
            assert name != null && !name.isEmpty() && offset == 0 && length == size;
            failAt(Failure.OPEN_WRITE);
            writing = true;
            return sink;
        }

        public void fsync(OutputStream stream) throws IOException {
            assert stream == sink && bytes == size && !streamClosed && !sessionClosed;
            failAt(Failure.FSYNC);
            synced = true;
        }

        public void commit(IntentSender sender) {
            commitAttempts++;
            assert sender == result && synced && streamClosed && !sessionClosed;
            if (failure == Failure.COMMIT) {
                failureInjected = true;
                throw new IllegalStateException("simulated commit failure");
            }
            committed = true;
        }

        @Override public void close() { sessionClosed = true; }
    }
}
