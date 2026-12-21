package com.github.egui_mobile;

import android.app.NativeActivity;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.ActivityInfo;
import android.content.pm.PackageInstaller;
import android.content.pm.PackageManager;
import android.os.Build;
import android.os.Bundle;
import android.os.SystemClock;
import android.text.Editable;
import android.text.InputType;
import android.text.TextWatcher;
import android.util.Log;
import android.view.ActionMode;
import android.view.KeyEvent;
import android.view.Menu;
import android.view.MenuItem;
import android.view.View;
import android.view.WindowInsets;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;
import android.widget.EditText;
import android.widget.FrameLayout;
import java.io.File;
import java.io.IOException;
import java.util.ArrayList;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.atomic.AtomicReference;

/** NativeActivity with a hidden EditText so the IME gets a real InputConnection. */
public class EguiNativeActivity extends NativeActivity {
    static final boolean TRACE = EguiImeBridge.TRACE;
    private EditText imeEdit;
    private volatile boolean updatingFromNative;
    /** True while commitText/delete/etc. so caret moves do not enqueue racing S events. */
    volatile boolean suppressSelectionEnqueue;
    private volatile boolean softImeRequested;
    private long lastShowUptimeMs;
    private final ConcurrentLinkedQueue<String> pending = new ConcurrentLinkedQueue<>();
    /** InputConnection batch depth; selection enqueues are deferred until the batch closes. */
    private int batchDepth;
    private boolean batchSawSelChange;
    /** The keyboard went away without the app asking (back button/gesture). */
    private volatile boolean imeDismissed;
    private boolean imeInsetVisible;
    // Insets can briefly report hidden while Android reattaches an input connection
    // (e.g. rotation or an IME restart). Confirm the settled root state before ending
    // the editing session; an immediate hide here cancels Android's pending show.
    private static final long IME_HIDE_SETTLE_MS = 300;
    private final Runnable confirmImeDismissed = () -> {
        EditText edit = imeEdit;
        if (!softImeRequested || edit == null) return;
        WindowInsets insets = edit.getRootWindowInsets();
        if (insets != null && !insets.isVisible(WindowInsets.Type.ime())) {
            noteImeDismissed();
        }
    };
    /** Focused field is a password (egui IMEOutput.purpose); read by onCreateInputConnection. */
    private volatile boolean imePassword;
    /** {@link #setImeKind} codes, matching egui-android's ime_bridge::set_ime_kind. */
    static final int IME_KIND_TEXT = 0;
    static final int IME_KIND_NUMBER = 1;
    /** Keyboard kind the app marked the focused field with; read by onCreateInputConnection. */
    private volatile int imeKind = IME_KIND_TEXT;
    /** The hidden EditText's text after its last change, readable from the render thread. */
    private volatile String imeTextSnapshot = "";
    private final ConcurrentLinkedQueue<String> storeRequests = new ConcurrentLinkedQueue<>();
    /** Latest unread ACTION_VIEW data URI; a newer link replaces an unread one. */
    private final AtomicReference<String> deepLink = new AtomicReference<>();
    private EguiStoreBridge storeBridge;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        // NativeActivity dlopens the native lib directly, so ART never registers it and
        // nativeImeWake fails to resolve ("No implementation found"). loadLibrary registers
        // it with ART first; NativeActivity's own load then reuses the same handle.
        try {
            ActivityInfo ai =
                    getPackageManager()
                            .getActivityInfo(getComponentName(), PackageManager.GET_META_DATA);
            String libname = ai.metaData != null ? ai.metaData.getString("android.app.lib_name") : null;
            System.loadLibrary(libname != null ? libname : "main");
        } catch (Throwable t) {
            // nativeImeWake stays unresolved; Rust falls back to polling while the IME is up.
        }
        applyDefaultTheme();
        super.onCreate(savedInstanceState);
        registerInstallReceiver();
        storeBridge = new EguiStoreBridge(this);
        receiveStoreIntent(getIntent());
        if (savedInstanceState == null) receiveDeepLink(getIntent());
    }

    /** Dark DeviceDefault theme for an activity whose manifest names no theme. */
    private void applyDefaultTheme() {
        try {
            if (getPackageManager().getActivityInfo(getComponentName(), 0).getThemeResource() == 0) {
                setTheme(android.R.style.Theme_DeviceDefault_NoActionBar);
                Log.i("EguiTheme", "manifest names no theme; using Theme.DeviceDefault.NoActionBar");
            }
        } catch (Throwable t) {
            Log.w("EguiTheme", "default theme not applied: " + t);
        }
    }

    /** The activity is leaving the foreground. Rust turns this into `EguiApp::on_pause`, which is
     * an app's last chance to flush work before the OS may reap the process. */
    @Override
    protected void onPause() {
        super.onPause();
        reportActive(false);
    }

    @Override
    protected void onResume() {
        super.onResume();
        reportActive(true);
        if(storeBridge!=null) storeBridge.check(false);
    }

    @Override protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);setIntent(intent);receiveStoreIntent(intent);receiveDeepLink(intent);
    }
    private void receiveDeepLink(Intent intent) {
        if (intent == null || !Intent.ACTION_VIEW.equals(intent.getAction())) return;
        // Skips the original intent replayed when a link-launched task is reopened from Recents.
        if ((intent.getFlags() & Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) != 0) return;
        String uri = intent.getDataString();
        if (uri == null || uri.length() > 16384) return;
        deepLink.set(uri);
        try { nativeImeWake(); } catch (Throwable ignored) {}
    }
    /** Consumed once by the native app; never log URLs, which can contain pairing credentials. */
    public String takeDeepLink() {
        String uri = deepLink.getAndSet(null);
        return uri == null ? "" : uri;
    }
    private void receiveStoreIntent(Intent intent) {
        if(!EguiStoreBridge.STORE.equals(getPackageName()) || intent==null)return;
        try {
            org.json.JSONObject request=new org.json.JSONObject();
            android.net.Uri uri=intent.getData();
            if(uri!=null && "eguiappstore".equals(uri.getScheme()) && "join".equals(uri.getHost())) {
                request.put("server",uri.getQueryParameter("server"));request.put("code",uri.getQueryParameter("code"));
            } else if("com.kingsofalchemy.appstore.OPEN_APP".equals(intent.getAction())) {
                request.put("package",intent.getStringExtra("package"));
            } else return;
            if(storeRequests.size()<4)storeRequests.add(request.toString());
            try {nativeImeWake();}catch(Throwable ignored){}
        } catch(Exception ignored){}
    }
    public String takeStoreRequest(){String s=storeRequests.poll();return s==null?"":s;}
    public boolean storeAvailable(){return storeBridge!=null && storeBridge.available();}
    public void checkStoreUpdate(){runOnUiThread(()->{if(storeBridge!=null)storeBridge.check(true);});}
    public void openAppStore(){runOnUiThread(()->{if(storeBridge!=null)storeBridge.open();});}
    public void configureStoreUpdates(){runOnUiThread(()->StoreUpdatesJob.schedule(this));}

    private void reportActive(boolean active) {
        if (nativeLifecycleBroken) return;
        try {
            nativeSetActive(active);
        } catch (Throwable t) {
            // Older native lib without the export — the app simply gets no pause callback.
            nativeLifecycleBroken = true;
            Log.i("EguiLifecycle", "nativeSetActive unavailable: " + t);
        }
    }

    @Override
    protected void onDestroy() {
        if (imeEdit != null) imeEdit.removeCallbacks(confirmImeDismissed);
        if (installReceiver != null) {
            try {
                unregisterReceiver(installReceiver);
            } catch (Throwable ignored) {
                // Already gone; unregistering twice throws.
            }
            installReceiver = null;
        }
        super.onDestroy();
    }

    // ── PackageInstaller result ──────────────────────────────────────────────
    //
    // `HostExt::self_update` commits its session against a `com.egui.SELF_UPDATE` broadcast
    // PendingIntent. Without a receiver the install is fire-and-forget: the confirm dialog never
    // appears (STATUS_PENDING_USER_ACTION is delivered as a broadcast, not raised by the system),
    // and a refusal is silent. This latches the outcome for Rust to drain.

    /** Broadcast the install session reports its outcome on. */
    private static final String INSTALL_ACTION = "com.egui.SELF_UPDATE";

    private static final String INSTALL_REQUEST = "com.egui.INSTALL_REQUEST";
    private volatile BroadcastReceiver installReceiver;
    private volatile long installRequest;
    private boolean copyingApk;
    /** 0 pending, 1 installed, 2 failed. Access under the activity lock. */
    private int installStatus;
    private String installMessage = "";

    private synchronized void installResult(long request, int status, String message) {
        if (request != installRequest) return;
        installMessage = message;
        installStatus = status;
    }

    /** Called by the render thread. Only the path crosses JNI. */
    public synchronized void installApk(String path) {
        // A duplicate request must not invalidate the first session's confirmation.
        if (copyingApk) return;
        final long request = SystemClock.elapsedRealtimeNanos();
        installRequest = request;
        installStatus = 0;
        installMessage = "";
        if (installReceiver == null) {
            installResult(request, 2, "Installer unavailable.");
            return;
        }
        copyingApk = true;
        try {
            new Thread(() -> stageApk(path, request), "egui-install").start();
        } catch (RuntimeException | OutOfMemoryError e) {
            copyingApk = false;
            installResult(request, 2, "Could not start the installer.");
            Log.e("EguiHost", "Cannot start install worker", e);
        }
    }

    private void stageApk(String path, long request) {
        try {
            Intent intent = new Intent(INSTALL_ACTION).setPackage(getPackageName());
            intent.putExtra(INSTALL_REQUEST, request);
            // PackageInstaller fills in status and the confirmation intent.
            int flags = PendingIntent.FLAG_UPDATE_CURRENT;
            if (Build.VERSION.SDK_INT >= 31) flags |= PendingIntent.FLAG_MUTABLE;
            PendingIntent result = PendingIntent.getBroadcast(this, (int) request, intent, flags);
            ApkInstaller.install(getPackageManager().getPackageInstaller(), new File(path), result.getIntentSender());
        } catch (IOException | RuntimeException | OutOfMemoryError e) {
            Log.e("EguiHost", "Failed to stage APK", e);
            installResult(request, 2, "Could not prepare the APK (" + e.getClass().getSimpleName() + ").");
        } finally {
            synchronized (this) {
                copyingApk = false;
            }
        }
    }

    private void registerInstallReceiver() {
        installReceiver =
                new BroadcastReceiver() {
                    @Override
                    public void onReceive(Context context, Intent intent) {
                        long request = intent.getLongExtra(INSTALL_REQUEST, -1);
                        if (request != installRequest) return;
                        int status =
                                intent.getIntExtra(
                                        PackageInstaller.EXTRA_STATUS,
                                        PackageInstaller.STATUS_FAILURE);
                        if (status == PackageInstaller.STATUS_PENDING_USER_ACTION) {
                            Intent confirm = intent.getParcelableExtra(Intent.EXTRA_INTENT);
                            if (confirm == null) {
                                installResult(request, 2, "The installer did not send a confirmation dialog.");
                                return;
                            }
                            try {
                                startActivity(confirm.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
                            } catch (RuntimeException e) {
                                Log.e("EguiHost", "Cannot open install dialog", e);
                                installResult(request, 2, "Could not open the install dialog.");
                            }
                            return;
                        }
                        String detail = intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE);
                        if (status == PackageInstaller.STATUS_SUCCESS) {
                            installResult(request, 1, "");
                        } else {
                            installResult(request, 2, detail != null && !detail.isEmpty()
                                    ? detail : "Install failed (status " + status + ")");
                        }
                    }
                };
        IntentFilter filter = new IntentFilter(INSTALL_ACTION);
        try {
            if (Build.VERSION.SDK_INT >= 33) {
                // Fired by our own PendingIntent, so it is app-internal; targetSdk 34+ rejects a
                // registration that does not say so.
                registerReceiver(installReceiver, filter, Context.RECEIVER_NOT_EXPORTED);
            } else {
                registerReceiver(installReceiver, filter);
            }
        } catch (Throwable t) {
            installReceiver = null;
            Log.w("EguiHost", "install receiver not registered: " + t);
        }
    }

    /**
     * Raise the system's photos-and-videos permission dialog.
     *
     * <p>Both kinds at once, because a picker switches between them and asking twice would mean two
     * dialogs. On Android 14+ {@code READ_MEDIA_VISUAL_USER_SELECTED} rides along: left out of the
     * ask, the system's "Select photos" choice comes back as a flat denial.
     *
     * <p>Lives here rather than in Rust so it runs on the UI thread — {@code requestPermissions}
     * goes through {@code startActivityForResult}, which the render thread must not drive. There is
     * no result callback; the caller polls {@code checkSelfPermission}.
     */
    public void requestMediaPermissions() {
        final String[] perms;
        if (Build.VERSION.SDK_INT >= 34) {
            perms =
                    new String[] {
                        "android.permission.READ_MEDIA_IMAGES",
                        "android.permission.READ_MEDIA_VIDEO",
                        "android.permission.READ_MEDIA_VISUAL_USER_SELECTED",
                    };
        } else if (Build.VERSION.SDK_INT >= 33) {
            perms =
                    new String[] {
                        "android.permission.READ_MEDIA_IMAGES", "android.permission.READ_MEDIA_VIDEO",
                    };
        } else {
            perms = new String[] {"android.permission.READ_EXTERNAL_STORAGE"};
        }
        runOnUiThread(
                () -> {
                    try {
                        requestPermissions(perms, REQUEST_MEDIA_PERMS);
                    } catch (Throwable t) {
                        Log.w("EguiHost", "media permission dialog failed: " + t);
                    }
                });
    }

    /** `requestPermissions` code. The result is polled via checkSelfPermission, not dispatched. */
    public static final int REQUEST_MEDIA_PERMS = 0x5671;

    /** Read and clear the install outcome: 0 nothing, 1 installed, 2 failed. */
    public synchronized int takeInstallStatus() {
        int was = installStatus;
        installStatus = 0;
        return was;
    }

    /** Why the last install failed, or "". Read after {@link #takeInstallStatus()}. */
    public synchronized String getInstallMessage() {
        String msg = installMessage;
        return msg == null ? "" : msg;
    }

    /** Suppress Android's selection/insertion ActionMode — it dismisses the soft keyboard. */
    private static final ActionMode.Callback NO_ACTION_MODE =
            new ActionMode.Callback() {
                @Override
                public boolean onCreateActionMode(ActionMode mode, Menu menu) {
                    return false;
                }

                @Override
                public boolean onPrepareActionMode(ActionMode mode, Menu menu) {
                    return false;
                }

                @Override
                public boolean onActionItemClicked(ActionMode mode, MenuItem item) {
                    return false;
                }

                @Override
                public void onDestroyActionMode(ActionMode mode) {}
            };

    public void ensureImeView() {
        if (imeEdit != null) {
            return;
        }
        final EguiNativeActivity self = this;
        EditText edit = new EditText(this) {
            @Override
            public InputConnection onCreateInputConnection(EditorInfo outAttrs) {
                InputConnection base = super.onCreateInputConnection(outAttrs);
                if (base == null) {
                    return null;
                }
                outAttrs.imeOptions = outAttrs.imeOptions | EditorInfo.IME_FLAG_NO_FULLSCREEN;
                // A password variation stops the keyboard suggesting, autocorrecting and
                // learning the secret; it also suppresses the personalized-learning store.
                outAttrs.inputType =
                        self.imePassword
                                ? InputType.TYPE_CLASS_TEXT
                                        | InputType.TYPE_TEXT_VARIATION_PASSWORD
                                : InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_MULTI_LINE;
                if (self.imePassword) {
                    outAttrs.imeOptions =
                            outAttrs.imeOptions | EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING;
                } else if (self.imeKind == IME_KIND_NUMBER) {
                    // Signed decimal keypad whose action key reads Done.
                    outAttrs.inputType =
                            InputType.TYPE_CLASS_NUMBER
                                    | InputType.TYPE_NUMBER_FLAG_DECIMAL
                                    | InputType.TYPE_NUMBER_FLAG_SIGNED;
                    outAttrs.imeOptions =
                            (outAttrs.imeOptions
                                            & ~(EditorInfo.IME_MASK_ACTION
                                                    | EditorInfo.IME_FLAG_NO_ENTER_ACTION))
                                    | EditorInfo.IME_ACTION_DONE;
                }
                if (TRACE) Log.i("EguiIme", "onCreateInputConnection");
                return new EguiImeBridge(base, self);
            }

            @Override
            public boolean onKeyPreIme(int keyCode, KeyEvent event) {
                // Back with the keyboard up = dismiss. Predictive back (API 33+) routes this
                // through the IME's own OnBackInvokedCallback instead, so the insets listener
                // below is the primary signal and this is the pre-33 path.
                if (keyCode == KeyEvent.KEYCODE_BACK
                        && event != null
                        && event.getAction() == KeyEvent.ACTION_UP) {
                    noteImeDismissed();
                }
                return super.onKeyPreIme(keyCode, event);
            }

            @Override
            protected void onSelectionChanged(int selStart, int selEnd) {
                super.onSelectionChanged(selStart, selEnd);
                // Trackpad / explicit setSelection only — not caret churn from commitText.
                if (!updatingFromNative && !suppressSelectionEnqueue) {
                    if (batchDepth > 0) {
                        batchSawSelChange = true;
                    } else {
                        enqueueSelection();
                    }
                }
            }
        };
        edit.setBackgroundColor(0);
        edit.setAlpha(0f);
        edit.setFocusable(true);
        edit.setFocusableInTouchMode(true);
        edit.setCursorVisible(false);
        edit.setTextIsSelectable(true);
        // egui draws Paste/Copy/Cut/Select-all; Android's ActionMode closes the IME on Select All.
        edit.setCustomSelectionActionModeCallback(NO_ACTION_MODE);
        edit.setCustomInsertionActionModeCallback(NO_ACTION_MODE);
        // The two callbacks above kill the *standard* ActionMode, but some OEM shells (Samsung's
        // among them) raise their own cut/copy/paste panel off a long-press on the focused field.
        // That panel floats over the app's own input row. The hidden EditText is a keyboard proxy —
        // egui owns every visible caret and selection — so a long-press on it has nothing to offer
        // and is consumed here. `setTextIsSelectable(true)` is deliberately left alone: the IME
        // bridge needs programmatic selection for the spacebar-trackpad cursor.
        edit.setLongClickable(false);
        edit.setOnLongClickListener(v -> true);
        // 1×1 on-screen (not off-screen): some IMEs refuse InputConnection for views outside the window.
        FrameLayout.LayoutParams params = new FrameLayout.LayoutParams(1, 1);
        addContentView(edit, params);
        // The IME can go away with no input event the app can see (back button/gesture, IME's own
        // dismiss key). A stable visible→hidden edge is dismissal; an intermediate
        // hidden layout during input-connection reattachment must not clear focus.
        if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.R) {
            edit.setOnApplyWindowInsetsListener(
                    (v, insets) -> {
                        boolean visible = insets.isVisible(WindowInsets.Type.ime());
                        if (visible) {
                            v.removeCallbacks(confirmImeDismissed);
                        } else if (imeInsetVisible && softImeRequested) {
                            v.removeCallbacks(confirmImeDismissed);
                            v.postDelayed(confirmImeDismissed, IME_HIDE_SETTLE_MS);
                        }
                        imeInsetVisible = visible;
                        return v.onApplyWindowInsets(insets);
                    });
        }
        edit.addTextChangedListener(
                new TextWatcher() {
                    @Override
                    public void beforeTextChanged(CharSequence s, int start, int count, int after) {}

                    @Override
                    public void onTextChanged(CharSequence s, int start, int before, int count) {}

                    @Override
                    public void afterTextChanged(Editable s) {
                        imeTextSnapshot = s.toString();
                    }
                });
        imeEdit = edit;
    }

    /** Latch a keyboard dismissal the app never asked for; Rust drains it and drops focus.
     * Drops the dead session's queued events so they cannot block the next session's seed. */
    void noteImeDismissed() {
        if (imeEdit != null) imeEdit.removeCallbacks(confirmImeDismissed);
        imeDismissed = true;
        softImeRequested = false;
        lastShowUptimeMs = 0;
        pending.clear();
        batchDepth = 0;
        batchSawSelChange = false;
        if (TRACE) Log.i("EguiIme", "ime dismissed externally");
        if (!nativeWakeBroken) {
            try {
                nativeImeWake();
            } catch (Throwable t) {
                nativeWakeBroken = true;
            }
        }
    }

    /** VpnService.prepare() consent request code, and the latched result: 0 none, 1 ok, 2 denied. */
    public static final int REQUEST_VPN_CONSENT = 0x5670;

    private volatile int vpnConsent;

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode == REQUEST_VPN_CONSENT) {
            vpnConsent = resultCode == RESULT_OK ? 1 : 2;
        }
    }

    /** Read and clear the VPN consent result. */
    public int takeVpnConsent() {
        int was = vpnConsent;
        vpnConsent = 0;
        return was;
    }

    /** Read and clear the external-dismissal latch. */
    public boolean takeImeDismissed() {
        boolean was = imeDismissed;
        imeDismissed = false;
        return was;
    }

    /** Current selection as an S event with code-point offsets. */
    private void enqueueSelection() {
        enqueueSelectionKind("S");
    }

    /** Current selection as a strong U event: survives mutations earlier in the same batch. */
    void enqueueSelectionStrong() {
        enqueueSelectionKind("U");
    }

    private void enqueueSelectionKind(String kind) {
        EditText edit = imeEdit;
        Editable ed = edit != null ? edit.getText() : null;
        if (ed == null) {
            return;
        }
        int s = Math.max(0, edit.getSelectionStart());
        int e = Math.max(0, edit.getSelectionEnd());
        enqueue(kind + "\t" + Character.codePointCount(ed, 0, Math.min(s, ed.length()))
                + "\t" + Character.codePointCount(ed, 0, Math.min(e, ed.length())));
    }

    void imeBatchBegin() {
        if (batchDepth == 0) {
            batchSawSelChange = false;
        }
        batchDepth++;
    }

    void imeBatchEnd() {
        if (batchDepth > 0) {
            batchDepth--;
        }
        // Selection settled by the batch (trackpad moves, or a caret placed after the batch's
        // last mutation). Emitted as a strong U event so mutations earlier in the same drained
        // batch cannot suppress it on the Rust side.
        if (batchDepth == 0 && batchSawSelChange) {
            batchSawSelChange = false;
            if (!updatingFromNative && !suppressSelectionEnqueue) {
                enqueueSelectionStrong();
            }
        }
    }

    Editable imeEditable() {
        EditText edit = imeEdit;
        return edit != null ? edit.getText() : null;
    }

    /** Apply DEL/FORWARD_DEL to the hidden Editable: composing span, else selection, else one
     * code point — the same range egui deletes for the key from the native queue.
     * Returns {deletedCodePoints, spanStartCodePoint} so Rust can delete the identical range. */
    /** One code point deleted from inside the live composing span, returning the span's new text
     *  — or null when the caret is not inside one and the caller should delete normally.
     *
     *  A DEL key while a word is composing is a backspace within that word, not a request to drop
     *  it: keyboards that shorten the composition themselves say so with setComposingText, and
     *  this is the same event by a different route. Deleting the whole span (which is what the
     *  caret-and-composing union in {@link #mirrorDeleteKey} does) loses the whole word on the
     *  first backspace of any un-accepted suggestion. */
    String mirrorDeleteInComposition(boolean backspace) {
        EditText edit = imeEdit;
        Editable ed = edit != null ? edit.getText() : null;
        if (ed == null) {
            return null;
        }
        int a = Math.max(0, edit.getSelectionStart());
        int b = Math.max(0, edit.getSelectionEnd());
        // A real selection is deleted wholesale, composing or not.
        if (a != b) {
            return null;
        }
        int cs = BaseInputConnection.getComposingSpanStart(ed);
        int ce = BaseInputConnection.getComposingSpanEnd(ed);
        if (cs < 0 || ce < cs) {
            return null;
        }
        int from;
        int to;
        if (backspace) {
            // At the span's start there is nothing of the word behind the caret: that delete
            // belongs to the text before it, which the caller handles.
            if (a <= cs) {
                return null;
            }
            from = Character.offsetByCodePoints(ed, a, -1);
            to = a;
        } else {
            if (a >= ce) {
                return null;
            }
            from = a;
            to = Character.offsetByCodePoints(ed, a, 1);
        }
        suppressSelectionEnqueue = true;
        try {
            ed.delete(from, to);
            // The span follows its own text; an emptied one may be dropped entirely.
            int ns = BaseInputConnection.getComposingSpanStart(ed);
            int ne = BaseInputConnection.getComposingSpanEnd(ed);
            return ns >= 0 && ne >= ns ? ed.subSequence(ns, ne).toString() : "";
        } finally {
            suppressSelectionEnqueue = false;
        }
    }

    int[] mirrorDeleteKey(boolean backspace) {
        EditText edit = imeEdit;
        Editable ed = edit != null ? edit.getText() : null;
        if (ed == null) {
            return new int[] {0, 0};
        }
        suppressSelectionEnqueue = true;
        try {
            int a = Math.max(0, edit.getSelectionStart());
            int b = Math.max(0, edit.getSelectionEnd());
            if (a > b) {
                int t = a;
                a = b;
                b = t;
            }
            int ca = BaseInputConnection.getComposingSpanStart(ed);
            int cb = BaseInputConnection.getComposingSpanEnd(ed);
            if (ca >= 0 && cb >= ca) {
                a = ca;
                b = cb;
            }
            if (a == b) {
                if (backspace && a > 0) {
                    a = Character.offsetByCodePoints(ed, a, -1);
                } else if (!backspace && b < ed.length()) {
                    b = Character.offsetByCodePoints(ed, b, 1);
                }
            }
            int startCp = Character.codePointCount(ed, 0, a);
            int deletedCp = Character.codePointCount(ed, a, b);
            if (a != b) {
                ed.delete(a, b);
            }
            return new int[] {deletedCp, startCp};
        } finally {
            suppressSelectionEnqueue = false;
        }
    }

    int imeSelStart() {
        EditText edit = imeEdit;
        return edit != null ? Math.max(0, edit.getSelectionStart()) : 0;
    }

    int imeSelEnd() {
        EditText edit = imeEdit;
        return edit != null ? Math.max(0, edit.getSelectionEnd()) : 0;
    }

    /** Compact EditText state for trace logs: text, selection, composing span (UTF-16 offsets). */
    String imeStateDump() {
        EditText edit = imeEdit;
        Editable ed = edit != null ? edit.getText() : null;
        if (edit == null || ed == null) {
            return "<no edit>";
        }
        String t = ed.toString();
        if (t.length() > 80) {
            t = t.substring(0, 40) + "…" + t.substring(t.length() - 35);
        }
        return "\"" + t + "\" sel=" + edit.getSelectionStart() + ".." + edit.getSelectionEnd()
                + " comp=" + BaseInputConnection.getComposingSpanStart(ed)
                + ".." + BaseInputConnection.getComposingSpanEnd(ed);
    }

    /** Clamped UTF-16 offset for a code-point offset into `ed`. */
    private static int cpToUtf16(Editable ed, int cp) {
        int len = ed.length();
        int cpLen = Character.codePointCount(ed, 0, len);
        if (cp <= 0) {
            return 0;
        }
        if (cp >= cpLen) {
            return len;
        }
        return Character.offsetByCodePoints(ed, 0, cp);
    }

    /** Replace EditText contents/selection from egui; start/end are code-point offsets.
     * `restart` asserts the mirror is untrusted: undrained IC events are dropped wholesale and
     * the IME session restarts over the pushed document. Without it, undrained events skip the
     * push and a "Y" marker tells Rust to invalidate its mirror record and reseed. */
    public void setImeState(String text, int start, int end, boolean restart) {
        runOnUiThread(
                () -> {
                    ensureImeView();
                    EditText edit = imeEdit;
                    if (edit == null) {
                        return;
                    }
                    if (!pending.isEmpty()) {
                        if (restart) {
                            pending.clear();
                        } else {
                            pending.offer("Y\t");
                            if (TRACE) Log.i("EguiIme", "setImeState skipped (pending IC events)");
                            return;
                        }
                    }
                    updatingFromNative = true;
                    try {
                        CharSequence curCs = edit.getText();
                        String cur = curCs != null ? curCs.toString() : "";
                        boolean changed = !cur.equals(text);
                        // Callers never push mid-composition, so a live span is stale.
                        Editable curEd = edit.getText();
                        if (curEd != null
                                && BaseInputConnection.getComposingSpanStart(curEd) >= 0) {
                            edit.clearComposingText();
                        }
                        if (changed) {
                            edit.setText(text);
                        }
                        Editable after = edit.getText();
                        if (after == null) {
                            return;
                        }
                        int s = cpToUtf16(after, start);
                        int e = cpToUtf16(after, end);
                        if (edit.getSelectionStart() != s || edit.getSelectionEnd() != e) {
                            edit.setSelection(s, e);
                        }
                        if (restart) {
                            InputMethodManager imm =
                                    (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
                            imm.restartInput(edit);
                        }
                        if (TRACE) {
                            Log.i("EguiIme", "setImeState restart=" + restart
                                    + " => " + imeStateDump());
                        }
                    } finally {
                        updatingFromNative = false;
                    }
                });
    }

    /** Move only the EditText caret (code-point offsets); optionally end composition first.
     * Skipped while undrained IC events exist — Rust's caret math predates them; a "Y" marker
     * tells Rust to invalidate its mirror record and reseed. */
    public void setImeSelection(int start, int end, boolean clearComposing) {
        runOnUiThread(
                () -> {
                    EditText edit = imeEdit;
                    Editable ed = edit != null ? edit.getText() : null;
                    if (edit == null || ed == null) {
                        return;
                    }
                    if (!pending.isEmpty()) {
                        pending.offer("Y\t");
                        if (TRACE) Log.i("EguiIme", "setImeSelection skipped (pending IC events)");
                        return;
                    }
                    updatingFromNative = true;
                    try {
                        if (clearComposing) {
                            edit.clearComposingText();
                        }
                        int s = cpToUtf16(ed, start);
                        int e = cpToUtf16(ed, end);
                        if (edit.getSelectionStart() != s || edit.getSelectionEnd() != e) {
                            edit.setSelection(s, e);
                        }
                        if (TRACE) Log.i("EguiIme", "setImeSelection => " + imeStateDump());
                    } finally {
                        updatingFromNative = false;
                    }
                });
    }

    /** Bind the hidden EditText without requesting a new IME show animation. */
    public void bindIme() {
        runOnUiThread(
                () -> {
                    ensureImeView();
                    EditText edit = imeEdit;
                    if (edit == null) {
                        return;
                    }
                    edit.setVisibility(View.VISIBLE);
                    if (!edit.hasFocus()) {
                        edit.requestFocus();
                    }
                });
    }

    /**
     * Set whether the focused egui field is a password. The input type lives in EditorInfo, so a
     * change only reaches the keyboard through restartInput — which re-runs
     * onCreateInputConnection rather than mutating the EditText's selectable/cursor state.
     */
    public void setImePassword(boolean password) {
        runOnUiThread(
                () -> {
                    if (imePassword == password) {
                        return;
                    }
                    imePassword = password;
                    EditText edit = imeEdit;
                    if (edit == null) {
                        return;
                    }
                    InputMethodManager imm =
                            (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
                    imm.restartInput(edit);
                    if (TRACE) Log.i("EguiIme", "setImePassword(" + password + ")");
                });
    }

    /** Set the focused field's keyboard kind (IME_KIND_*); restarts input unless a password field is focused. */
    public void setImeKind(int kind) {
        runOnUiThread(
                () -> {
                    if (imeKind == kind) {
                        return;
                    }
                    imeKind = kind;
                    EditText edit = imeEdit;
                    if (edit == null || imePassword) {
                        return;
                    }
                    InputMethodManager imm =
                            (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
                    imm.restartInput(edit);
                    if (TRACE) Log.i("EguiIme", "setImeKind(" + kind + ")");
                });
    }

    public void showIme() {
        runOnUiThread(() -> showImeInner(false));
    }

    /** Bypass the show throttle — used when winit hid the IME under the EditText bridge. */
    public void showImeForce() {
        runOnUiThread(() -> showImeInner(true));
    }

    private void showImeInner(boolean force) {
        ensureImeView();
        EditText edit = imeEdit;
        if (edit == null) {
            return;
        }
        edit.removeCallbacks(confirmImeDismissed);
        edit.setVisibility(View.VISIBLE);
        if (!edit.hasFocus()) {
            edit.requestFocus();
        }
        long now = SystemClock.uptimeMillis();
        // Rising-edge / throttled show — calling showSoftInput every frame cancels
        // the IME animation and flickers the keyboard (see logcat ImeTracker).
        if (!force && softImeRequested && now - lastShowUptimeMs < 400) {
            return;
        }
        softImeRequested = true;
        lastShowUptimeMs = now;
        // A stale latch from before this show would immediately tear the new session down.
        imeDismissed = false;
        InputMethodManager imm =
                (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
        imm.showSoftInput(edit, 0);
    }

    public void hideIme() {
        runOnUiThread(
                () -> {
                    EditText edit = imeEdit;
                    InputMethodManager imm =
                            (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
                    softImeRequested = false;
                    lastShowUptimeMs = 0;
                    // Our own hide must not latch as an external dismissal when the ime inset
                    // edge lands a few frames later.
                    imeDismissed = false;
                    imeInsetVisible = false;
                    // Rust stops draining once the session ends; leftovers would block the
                    // next session's seed.
                    pending.clear();
                    batchDepth = 0;
                    batchSawSelChange = false;
                    if (edit != null) {
                        edit.removeCallbacks(confirmImeDismissed);
                        imm.hideSoftInputFromWindow(edit.getWindowToken(), 0);
                        // Keep the view attached and focusable so the next showIme is reliable.
                        // GONE + clearFocus drops the InputConnection and lets the DecorView steal
                        // IME service, after which showSoftInput on the EditText is ignored.
                    }
                });
    }

    /** The hidden EditText's text, or null while IC events wait for Rust to drain them. */
    public String getImeTextIfSettled() {
        return pending.isEmpty() ? imeTextSnapshot : null;
    }

    /** Drop every undrained IC event now; safe from any thread. */
    public void discardPending() {
        int dropped = pending.size();
        pending.clear();
        if (TRACE && dropped > 0) Log.i("EguiIme", "discardPending dropped " + dropped);
    }

    public String[] takePending() {
        ArrayList<String> out = new ArrayList<>();
        while (true) {
            String e = pending.poll();
            if (e == null) {
                break;
            }
            out.add(e);
        }
        return out.toArray(new String[0]);
    }

    void enqueue(String event) {
        if (!updatingFromNative) {
            // A mutation inside a batch stales any selection change seen before it; only a
            // caret placed after the batch's last mutation survives to the batch-end U event.
            // F/R excluded: they reposition composition without mutating text.
            if (batchDepth > 0 && !event.isEmpty() && "TCDXK".indexOf(event.charAt(0)) >= 0) {
                batchSawSelChange = false;
            }
            pending.offer(event);
            if (!nativeWakeBroken) {
                try {
                    nativeImeWake();
                } catch (Throwable t) {
                    // Older native lib without the export — Rust falls back to polling.
                    nativeWakeBroken = true;
                    if (TRACE) Log.i("EguiIme", "nativeImeWake unavailable: " + t);
                }
            }
        }
    }

    /** Wakes the sleeping render loop so a queued IME event is applied this frame, not on the
     * next unrelated touch/key. Implemented in Rust (egui-android ime_bridge). */
    private static native void nativeImeWake();

    private static volatile boolean nativeWakeBroken;

    /** Wakes the render loop for an event queued outside the IME bridge. */
    static void wakeNative() {
        if (nativeWakeBroken) return;
        try {
            nativeImeWake();
        } catch (Throwable t) {
            nativeWakeBroken = true;
        }
    }

    private EguiNativeField nativeField;

    private EguiNativeField field() {
        if (nativeField == null) nativeField = new EguiNativeField(this);
        return nativeField;
    }

    /** Native text field over egui; see {@link EguiNativeField#show}. */
    public void fieldShow(
            long id, String text, int selStart, int selEnd, int x, int y, int w, int h,
            boolean multi, int maxLines, String hint, int textColor, int hintColor,
            int highlightColor, int caretColor, float textPx, String font,
            int padL, int padT, int padR, int padB, int kind, boolean password, int[] spans) {
        field().show(id, text, selStart, selEnd, x, y, w, h, multi, maxLines, hint, textColor,
                hintColor, highlightColor, caretColor, textPx, font, padL, padT, padR, padB, kind,
                password, spans);
    }

    public void fieldMove(int x, int y, int w, int h, boolean visible) {
        field().move(x, y, w, h, visible);
    }

    public void fieldSetText(String text, int selStart, int selEnd, int[] spans, int generation) {
        field().setText(text, selStart, selEnd, spans, generation);
    }

    public void fieldHide() {
        if (nativeField != null) nativeField.hide();
    }

    public String[] fieldTake() {
        return nativeField == null ? null : nativeField.take();
    }

    /** Foreground transitions, so Rust can fire `on_pause` / `on_resume`. Implemented in
     * egui-android's host. */
    private static native void nativeSetActive(boolean active);

    private static volatile boolean nativeLifecycleBroken;
}
