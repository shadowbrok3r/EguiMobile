package com.github.egui_mobile;

import android.app.Dialog;
import android.content.Context;
import android.content.res.ColorStateList;
import android.graphics.Typeface;
import android.graphics.drawable.ColorDrawable;
import android.graphics.drawable.GradientDrawable;
import android.os.Build;
import android.text.Editable;
import android.text.InputType;
import android.text.SpannableStringBuilder;
import android.text.Spanned;
import android.text.TextWatcher;
import android.text.style.BackgroundColorSpan;
import android.text.style.ForegroundColorSpan;
import android.text.style.UnderlineSpan;
import android.util.TypedValue;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.View;
import android.view.Window;
import android.view.WindowManager;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputMethodManager;
import android.widget.EditText;
import java.io.File;
import java.util.ArrayList;
import java.util.concurrent.ConcurrentLinkedQueue;

/**
 * A real EditText placed over an egui text field while it is being edited.
 *
 * <p>NativeActivity owns its window's surface, so views in the activity's own hierarchy never
 * draw. A PopupWindow draws but is a sub-window, where Android turns selection handles off, and a
 * bare WindowManager view has no DecorView to host the floating text toolbar. A Dialog is a
 * top-level application window with its own DecorView, so the field gets the keyboard, the caret,
 * selection handles, the magnifier and the cut/copy/paste toolbar exactly as in any other app.
 *
 * <p>Rust drives it through the activity (show, move, hide, set text) and drains its events with
 * {@link #take}. All view work happens on the UI thread.
 */
final class EguiNativeField {
    private final EguiNativeActivity activity;
    private final ConcurrentLinkedQueue<String> events = new ConcurrentLinkedQueue<>();
    private Dialog dialog;
    private EditText edit;
    private boolean applying;
    private boolean multiline;
    private long fieldId;
    private int lastHeight = -1;
    private String fontPath;
    /** Generation of the last text Rust pushed; tags text events so Rust drops stale ones. */
    private int generation;

    EguiNativeField(EguiNativeActivity activity) {
        this.activity = activity;
    }

    private void ensure() {
        if (dialog != null) return;
        edit =
                new EditText(activity) {
                    @Override
                    public boolean onKeyPreIme(int keyCode, KeyEvent event) {
                        // Back with the keyboard up ends the edit, like leaving any native field.
                        if (keyCode == KeyEvent.KEYCODE_BACK && event.getAction() == KeyEvent.ACTION_UP) {
                            push("B");
                        }
                        return super.onKeyPreIme(keyCode, event);
                    }

                    @Override
                    protected void onSelectionChanged(int selStart, int selEnd) {
                        super.onSelectionChanged(selStart, selEnd);
                        if (!applying && dialog != null && dialog.isShowing()) pushText();
                    }
                };
        edit.setBackground(null);
        edit.setIncludeFontPadding(false);
        edit.setGravity(Gravity.TOP | Gravity.START);
        edit.addTextChangedListener(
                new TextWatcher() {
                    @Override
                    public void beforeTextChanged(CharSequence s, int a, int b, int c) {}

                    @Override
                    public void onTextChanged(CharSequence s, int a, int b, int c) {}

                    @Override
                    public void afterTextChanged(Editable s) {
                        if (!applying) pushText();
                        edit.post(EguiNativeField.this::reportHeight);
                    }
                });
        edit.setOnEditorActionListener(
                (v, actionId, event) -> {
                    if (multiline) return false;
                    push("E");
                    return true;
                });
        edit.addOnLayoutChangeListener(
                (v, l, t, r, b, ol, ot, or, ob) -> reportHeight());

        dialog = new Dialog(activity);
        dialog.requestWindowFeature(Window.FEATURE_NO_TITLE);
        dialog.setContentView(edit);
        dialog.setCanceledOnTouchOutside(false);
        dialog.setCancelable(false);
        Window w = dialog.getWindow();
        w.setBackgroundDrawable(new ColorDrawable(0));
        w.clearFlags(WindowManager.LayoutParams.FLAG_DIM_BEHIND);
        // Touches outside the field reach egui's window underneath.
        w.addFlags(
                WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL
                        | WindowManager.LayoutParams.FLAG_LAYOUT_NO_LIMITS
                        | WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN);
        w.setWindowAnimations(0);
        w.setSoftInputMode(
                WindowManager.LayoutParams.SOFT_INPUT_ADJUST_NOTHING
                        | WindowManager.LayoutParams.SOFT_INPUT_STATE_ALWAYS_VISIBLE);
        WindowManager.LayoutParams lp = w.getAttributes();
        lp.gravity = Gravity.TOP | Gravity.LEFT;
        if (Build.VERSION.SDK_INT >= 28) {
            lp.layoutInDisplayCutoutMode =
                    WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS;
        }
        w.setAttributes(lp);
        w.getDecorView().setPadding(0, 0, 0, 0);
    }

    /** Text with the selection as code-point offsets, so Rust indexes it by char. */
    private void pushText() {
        Editable ed = edit.getText();
        String s = ed.toString();
        int a = Math.max(0, edit.getSelectionStart());
        int b = Math.max(0, edit.getSelectionEnd());
        push("T" + generation + "," + s.codePointCount(0, Math.min(a, s.length())) + ","
                + s.codePointCount(0, Math.min(b, s.length())) + "," + s);
    }

    private void reportHeight() {
        if (edit == null) return;
        int h = edit.getLayout() != null
                ? edit.getLayout().getHeight() + edit.getPaddingTop() + edit.getPaddingBottom()
                : edit.getHeight();
        if (h != lastHeight) {
            lastHeight = h;
            push("H" + h);
        }
    }

    private void push(String ev) {
        events.add(ev);
        EguiNativeActivity.wakeNative();
    }

    String[] take() {
        ArrayList<String> out = new ArrayList<>();
        String s;
        while ((s = events.poll()) != null) out.add(s);
        return out.isEmpty() ? null : out.toArray(new String[0]);
    }

    /**
     * Show the field for egui widget {@code id} at a pixel rect with its text, caret and style.
     * Colors are ARGB; sizes are px.
     */
    void show(
            long id, String text, int selStart, int selEnd, int x, int y, int w, int h,
            boolean multi, int maxLines, String hint, int textColor, int hintColor,
            int highlightColor, int caretColor, float textPx, String font,
            int padL, int padT, int padR, int padB, int kind, boolean password, int[] spans) {
        activity.runOnUiThread(
                () -> {
                    ensure();
                    fieldId = id;
                    generation = 0;
                    multiline = multi;
                    lastHeight = -1;
                    applying = true;
                    int type = InputType.TYPE_CLASS_TEXT;
                    if (kind == EguiNativeActivity.IME_KIND_NUMBER) {
                        type = InputType.TYPE_CLASS_NUMBER | InputType.TYPE_NUMBER_FLAG_DECIMAL
                                | InputType.TYPE_NUMBER_FLAG_SIGNED;
                    } else {
                        type |= InputType.TYPE_TEXT_FLAG_CAP_SENTENCES
                                | InputType.TYPE_TEXT_FLAG_AUTO_CORRECT;
                        if (multi) type |= InputType.TYPE_TEXT_FLAG_MULTI_LINE;
                        if (password) type = InputType.TYPE_CLASS_TEXT
                                | InputType.TYPE_TEXT_VARIATION_PASSWORD;
                    }
                    edit.setInputType(type);
                    edit.setImeOptions(
                            (multi ? EditorInfo.IME_ACTION_NONE : EditorInfo.IME_ACTION_DONE)
                                    | EditorInfo.IME_FLAG_NO_FULLSCREEN);
                    if (multi) {
                        edit.setSingleLine(false);
                        edit.setMaxLines(Math.max(1, maxLines));
                        edit.setVerticalScrollBarEnabled(true);
                    } else {
                        edit.setSingleLine(true);
                    }
                    edit.setTextSize(TypedValue.COMPLEX_UNIT_PX, textPx);
                    edit.setTextColor(textColor);
                    edit.setHintTextColor(hintColor);
                    edit.setHint(hint);
                    edit.setHighlightColor(highlightColor);
                    applyCaret(caretColor, highlightColor);
                    applyFont(font);
                    edit.setGravity(multi ? Gravity.TOP | Gravity.START : Gravity.CENTER_VERTICAL | Gravity.START);
                    edit.setPadding(padL, padT, padR, padB);
                    edit.setText(styled(text, spans));
                    int len = edit.getText().length();
                    edit.setSelection(clamp(utf16(text, selStart), len), clamp(utf16(text, selEnd), len));
                    applying = false;
                    place(x, y, w, h);
                    if (!dialog.isShowing()) dialog.show();
                    edit.requestFocus();
                    edit.post(
                            () -> {
                                InputMethodManager imm =
                                        (InputMethodManager)
                                                activity.getSystemService(Context.INPUT_METHOD_SERVICE);
                                if (imm != null) imm.showSoftInput(edit, InputMethodManager.SHOW_IMPLICIT);
                            });
                });
    }

    /** Move the field; {@code visible} false hides it without ending the edit. */
    void move(int x, int y, int w, int h, boolean visible) {
        activity.runOnUiThread(
                () -> {
                    if (dialog == null || !dialog.isShowing()) return;
                    place(x, y, w, h);
                    dialog.getWindow().getDecorView().setAlpha(visible ? 1f : 0f);
                });
    }

    /** Replace the text while editing, for changes made by the app (e.g. clearing after send). */
    void setText(String text, int selStart, int selEnd, int[] spans, int gen) {
        activity.runOnUiThread(
                () -> {
                    if (edit == null) return;
                    generation = gen;
                    applying = true;
                    edit.setText(styled(text, spans));
                    int len = edit.getText().length();
                    edit.setSelection(clamp(utf16(text, selStart), len), clamp(utf16(text, selEnd), len));
                    applying = false;
                });
    }

    void hide() {
        activity.runOnUiThread(
                () -> {
                    if (dialog == null || !dialog.isShowing()) return;
                    InputMethodManager imm =
                            (InputMethodManager) activity.getSystemService(Context.INPUT_METHOD_SERVICE);
                    if (imm != null) imm.hideSoftInputFromWindow(edit.getWindowToken(), 0);
                    edit.clearFocus();
                    dialog.dismiss();
                    fieldId = 0;
                });
    }

    private void place(int x, int y, int w, int h) {
        Window win = dialog.getWindow();
        WindowManager.LayoutParams lp = win.getAttributes();
        if (lp.x == x && lp.y == y && lp.width == w && lp.height == h) return;
        lp.x = x;
        lp.y = y;
        lp.width = Math.max(1, w);
        lp.height = Math.max(1, h);
        win.setAttributes(lp);
    }

    private void applyCaret(int caretColor, int handleColor) {
        if (Build.VERSION.SDK_INT < 29) return;
        GradientDrawable caret = new GradientDrawable();
        caret.setColor(caretColor);
        caret.setSize(Math.max(2, Math.round(2 * activity.getResources().getDisplayMetrics().density)), 1);
        edit.setTextCursorDrawable(caret);
        tint(edit.getTextSelectHandle(), handleColor);
        tint(edit.getTextSelectHandleLeft(), handleColor);
        tint(edit.getTextSelectHandleRight(), handleColor);
    }

    private static void tint(android.graphics.drawable.Drawable d, int color) {
        if (d != null) d.setTintList(ColorStateList.valueOf(color | 0xFF000000));
    }

    private void applyFont(String path) {
        if (path == null || path.isEmpty() || path.equals(fontPath)) return;
        try {
            if (new File(path).isFile()) {
                edit.setTypeface(Typeface.createFromFile(path));
                fontPath = path;
            }
        } catch (RuntimeException ignored) {
            // Keeps the system font.
        }
    }

    /** Text with runs of {start, end, color, background, underline} code points applied. */
    private static CharSequence styled(String text, int[] spans) {
        if (spans == null || spans.length < 5) return text;
        SpannableStringBuilder sb = new SpannableStringBuilder(text);
        int len = text.length();
        for (int i = 0; i + 4 < spans.length; i += 5) {
            int a = clamp(utf16(text, spans[i]), len);
            int b = clamp(utf16(text, spans[i + 1]), len);
            if (b <= a) continue;
            int flags = Spanned.SPAN_EXCLUSIVE_EXCLUSIVE;
            sb.setSpan(new ForegroundColorSpan(spans[i + 2]), a, b, flags);
            if ((spans[i + 3] >>> 24) != 0) sb.setSpan(new BackgroundColorSpan(spans[i + 3]), a, b, flags);
            if (spans[i + 4] != 0) sb.setSpan(new UnderlineSpan(), a, b, flags);
        }
        return sb;
    }

    private static int clamp(int v, int len) {
        return Math.max(0, Math.min(v, len));
    }

    /** Code-point offset to UTF-16 index. */
    private static int utf16(String s, int cp) {
        try {
            return s.offsetByCodePoints(0, Math.max(0, Math.min(cp, s.codePointCount(0, s.length()))));
        } catch (IndexOutOfBoundsException e) {
            return s.length();
        }
    }
}
