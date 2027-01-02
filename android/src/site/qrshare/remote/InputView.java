package site.qrshare.remote;

import android.content.Context;
import android.graphics.RectF;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.text.InputType;
import android.view.HapticFeedbackConstants;
import android.view.InputDevice;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.PointerIcon;
import android.view.View;
import android.view.ViewConfiguration;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;

/**
 * Transparent layer over the video: touch gestures (touchpad or direct touch), a physical
 * mouse (Bluetooth/OTG) and the Android soft keyboard (incl. Vietnamese composing IMEs).
 */
final class InputView extends View {
    interface Sink {
        Viewport viewport();
        void move(float nx, float ny);
        void button(int btn, boolean down, float nx, float ny);
        void wheel(int dx, int dy);
        void onViewportChanged();
        /** IME / soft key: a virtual key tap honouring the sticky modifiers. */
        void tapKey(int vk);
        void keyDown(int vk);
        void keyUp(int vk);
        void typeText(String text);
        void toggleKeyboard();
    }

    private final Sink sink;
    private final Handler ui = new Handler(Looper.getMainLooper());
    private final float slop;

    boolean touchpad = true;
    float speed = 1.0f;
    float curX = 0.5f, curY = 0.5f;

    // one-finger state
    private long downTime;
    private float downX, downY, lastX, lastY;
    private boolean moved, dragging, pendingDrag, longFired, multi;
    private int maxPointers;
    private long lastTapUp;
    private float lastTapX, lastTapY;
    // two-finger state
    private float startDist, lastDist, startMidX, startMidY, lastMidX, lastMidY;
    private int twoMode; // 0 undecided, 1 scroll/pan, 2 pinch
    private float wheelAccX, wheelAccY;

    private final Runnable longPress = new Runnable() {
        @Override
        public void run() {
            if (moved || multi || dragging) return;
            longFired = true;
            performHapticFeedback(HapticFeedbackConstants.LONG_PRESS);
            if (!touchpad) setCursorFromScreen(downX, downY);
            click(Native.BTN_RIGHT);
        }
    };

    InputView(Context c, Sink sink) {
        super(c);
        this.sink = sink;
        slop = ViewConfiguration.get(c).getScaledTouchSlop();
        setFocusable(true);
        setFocusableInTouchMode(true);
    }

    // ---------------------------------------------------------------- touch

    @Override
    public boolean onTouchEvent(MotionEvent e) {
        if (e.getToolType(0) == MotionEvent.TOOL_TYPE_MOUSE) return mouseTouch(e);
        final long now = SystemClock.uptimeMillis();
        switch (e.getActionMasked()) {
            case MotionEvent.ACTION_DOWN: {
                Diag.touches++;
                if (!hasFocus()) requestFocus();
                float x = e.getX(), y = e.getY();
                maxPointers = 1;
                multi = moved = dragging = longFired = false;
                downTime = now;
                downX = lastX = x;
                downY = lastY = y;
                pendingDrag = touchpad && now - lastTapUp < 320 && Math.hypot(x - lastTapX, y - lastTapY) < slop * 4;
                if (!touchpad) {
                    setCursorFromScreen(x, y);
                    sink.move(curX, curY);
                }
                ui.postDelayed(longPress, 520);
                return true;
            }
            case MotionEvent.ACTION_POINTER_DOWN: {
                ui.removeCallbacks(longPress);
                multi = true;
                maxPointers = Math.max(maxPointers, e.getPointerCount());
                if (dragging) {
                    sink.button(Native.BTN_LEFT, false, curX, curY);
                    dragging = false;
                }
                if (e.getPointerCount() == 2) {
                    startDist = lastDist = dist(e);
                    startMidX = lastMidX = midX(e);
                    startMidY = lastMidY = midY(e);
                    twoMode = 0;
                    wheelAccX = wheelAccY = 0;
                }
                return true;
            }
            case MotionEvent.ACTION_MOVE: {
                if (!multi) {
                    float x = e.getX(), y = e.getY();
                    if (!moved && Math.hypot(x - downX, y - downY) > slop) {
                        moved = true;
                        ui.removeCallbacks(longPress);
                        if (!touchpad) {
                            setCursorFromScreen(downX, downY);
                            sink.button(Native.BTN_LEFT, true, curX, curY);
                            dragging = true;
                        } else if (pendingDrag) {
                            sink.button(Native.BTN_LEFT, true, curX, curY);
                            dragging = true;
                        }
                    }
                    if (moved) {
                        if (touchpad) {
                            moveRelative(x - lastX, y - lastY);
                        } else {
                            setCursorFromScreen(x, y);
                            sink.move(curX, curY);
                        }
                    }
                    lastX = x;
                    lastY = y;
                } else if (e.getPointerCount() >= 2 && maxPointers == 2) {
                    float d = dist(e), mx = midX(e), my = midY(e);
                    if (twoMode == 0) {
                        if (Math.abs(d - startDist) > slop * 2.2f) twoMode = 2;
                        else if (Math.hypot(mx - startMidX, my - startMidY) > slop) twoMode = 1;
                    }
                    Viewport vp = sink.viewport();
                    if (twoMode == 2) {
                        if (lastDist > 1) vp.zoomAt(d / lastDist, mx, my);
                        vp.panBy(mx - lastMidX, my - lastMidY);
                        sink.onViewportChanged();
                    } else if (twoMode == 1) {
                        if (!touchpad && vp.zoom > 1.01f) {
                            vp.panBy(mx - lastMidX, my - lastMidY);
                            sink.onViewportChanged();
                        } else {
                            scrollBy(mx - lastMidX, my - lastMidY);
                        }
                    }
                    lastDist = d;
                    lastMidX = mx;
                    lastMidY = my;
                }
                return true;
            }
            case MotionEvent.ACTION_UP: {
                ui.removeCallbacks(longPress);
                long dt = now - downTime;
                if (dragging) {
                    sink.button(Native.BTN_LEFT, false, curX, curY);
                    dragging = false;
                } else if (!multi && !moved && !longFired && dt < 300) {
                    if (!touchpad) setCursorFromScreen(e.getX(), e.getY());
                    click(Native.BTN_LEFT);
                    lastTapUp = now;
                    lastTapX = e.getX();
                    lastTapY = e.getY();
                } else if (multi && twoMode == 0 && dt < 380) {
                    if (maxPointers == 2) {
                        if (!touchpad) setCursorFromScreen(startMidX, startMidY);
                        click(Native.BTN_RIGHT);
                    } else if (maxPointers >= 3) {
                        sink.toggleKeyboard();
                    }
                }
                return true;
            }
            case MotionEvent.ACTION_CANCEL: {
                Diag.cancels++;
                ui.removeCallbacks(longPress);
                if (dragging) sink.button(Native.BTN_LEFT, false, curX, curY);
                dragging = false;
                return true;
            }
            default:
                return true;
        }
    }

    private void click(int btn) {
        sink.button(btn, true, curX, curY);
        sink.button(btn, false, curX, curY);
    }

    private void moveRelative(float dx, float dy) {
        RectF r = sink.viewport().rect();
        float mag = (float) Math.hypot(dx, dy);
        float gain = speed * (1.15f + Math.min(mag / 14f, 1.9f)); // mild acceleration
        curX = clamp01(curX + dx * gain / Math.max(1f, r.width()));
        curY = clamp01(curY + dy * gain / Math.max(1f, r.height()));
        sink.move(curX, curY);
        Viewport vp = sink.viewport();
        if (vp.zoom > 1.001f) {
            vp.follow(curX, curY);
            sink.onViewportChanged();
        }
    }

    private void scrollBy(float dx, float dy) {
        // Natural scrolling, like the phone: finger up -> page goes down.
        wheelAccY += dy;
        wheelAccX += dx;
        int wy = 0, wx = 0;
        if (Math.abs(wheelAccY) >= 6) {
            wy = Math.round(wheelAccY * 3.2f);
            wheelAccY = 0;
        }
        if (Math.abs(wheelAccX) >= 6) {
            wx = Math.round(-wheelAccX * 3.2f);
            wheelAccX = 0;
        }
        if (wx != 0 || wy != 0) sink.wheel(wx, wy);
    }

    void setCursorFromScreen(float x, float y) {
        RectF r = sink.viewport().rect();
        curX = clamp01((x - r.left) / Math.max(1f, r.width()));
        curY = clamp01((y - r.top) / Math.max(1f, r.height()));
    }

    private static float clamp01(float v) {
        return v < 0 ? 0 : v > 1 ? 1 : v;
    }

    private static float dist(MotionEvent e) {
        return (float) Math.hypot(e.getX(0) - e.getX(1), e.getY(0) - e.getY(1));
    }

    private static float midX(MotionEvent e) {
        return (e.getX(0) + e.getX(1)) / 2f;
    }

    private static float midY(MotionEvent e) {
        return (e.getY(0) + e.getY(1)) / 2f;
    }

    // ---------------------------------------------------------------- physical mouse

    private static int mapButton(int b) {
        switch (b) {
            case MotionEvent.BUTTON_SECONDARY: return Native.BTN_RIGHT;
            case MotionEvent.BUTTON_TERTIARY: return Native.BTN_MIDDLE;
            case MotionEvent.BUTTON_BACK: return Native.BTN_X1;
            case MotionEvent.BUTTON_FORWARD: return Native.BTN_X2;
            default: return Native.BTN_LEFT;
        }
    }

    private boolean mouseTouch(MotionEvent e) {
        switch (e.getActionMasked()) {
            case MotionEvent.ACTION_BUTTON_PRESS:
                setCursorFromScreen(e.getX(), e.getY());
                sink.button(mapButton(e.getActionButton()), true, curX, curY);
                return true;
            case MotionEvent.ACTION_BUTTON_RELEASE:
                setCursorFromScreen(e.getX(), e.getY());
                sink.button(mapButton(e.getActionButton()), false, curX, curY);
                return true;
            case MotionEvent.ACTION_MOVE:
                setCursorFromScreen(e.getX(), e.getY());
                sink.move(curX, curY);
                return true;
            default:
                return true;
        }
    }

    @Override
    public boolean onGenericMotionEvent(MotionEvent e) {
        if (e.isFromSource(InputDevice.SOURCE_CLASS_POINTER)) {
            switch (e.getActionMasked()) {
                case MotionEvent.ACTION_HOVER_MOVE:
                case MotionEvent.ACTION_HOVER_ENTER:
                    setCursorFromScreen(e.getX(), e.getY());
                    sink.move(curX, curY);
                    return true;
                case MotionEvent.ACTION_SCROLL: {
                    float v = e.getAxisValue(MotionEvent.AXIS_VSCROLL);
                    float hz = e.getAxisValue(MotionEvent.AXIS_HSCROLL);
                    int wy = Math.round(v * 120), wx = Math.round(hz * 120);
                    if (wx != 0 || wy != 0) sink.wheel(wx, wy);
                    return true;
                }
                default:
                    break;
            }
        }
        return super.onGenericMotionEvent(e);
    }

    @Override
    public PointerIcon onResolvePointerIcon(MotionEvent event, int pointerIndex) {
        // The PC already draws its own cursor into the picture.
        return PointerIcon.getSystemIcon(getContext(), PointerIcon.TYPE_NULL);
    }

    // ---------------------------------------------------------------- soft keyboard

    @Override
    public boolean onCheckIsTextEditor() {
        return true;
    }

    @Override
    public InputConnection onCreateInputConnection(EditorInfo out) {
        out.inputType = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_MULTI_LINE
                | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS;
        out.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI | EditorInfo.IME_FLAG_NO_FULLSCREEN
                | EditorInfo.IME_ACTION_NONE | EditorInfo.IME_FLAG_NO_ENTER_ACTION;
        out.initialSelStart = out.initialSelEnd = 0;
        return new RemoteIc(this);
    }

    /**
     * Mirrors IME composing text onto the PC: when the composing word changes ("vie" -> "việ")
     * we send backspaces for the changed tail and type the new tail as Unicode.
     */
    private final class RemoteIc extends BaseInputConnection {
        private String composing = "";

        RemoteIc(View v) {
            super(v, false);
        }

        private void replaceComposing(String next) {
            String old = composing;
            int p = 0;
            int max = Math.min(old.length(), next.length());
            while (p < max && old.charAt(p) == next.charAt(p)) p++;
            int del = old.codePointCount(p, old.length());
            for (int i = 0; i < del; i++) sink.tapKey(KeyMap.VK_BACK);
            if (p < next.length()) emit(next.substring(p));
            composing = next;
        }

        private void emit(String s) {
            int start = 0;
            for (int i = 0; i < s.length(); i++) {
                if (s.charAt(i) == '\n') {
                    if (i > start) sink.typeText(s.substring(start, i));
                    sink.tapKey(KeyMap.VK_RETURN);
                    start = i + 1;
                }
            }
            if (start < s.length()) sink.typeText(s.substring(start));
        }

        @Override
        public boolean setComposingText(CharSequence text, int newCursorPosition) {
            replaceComposing(text == null ? "" : text.toString());
            return true;
        }

        @Override
        public boolean commitText(CharSequence text, int newCursorPosition) {
            replaceComposing(text == null ? "" : text.toString());
            composing = "";
            return true;
        }

        @Override
        public boolean finishComposingText() {
            composing = "";
            return true;
        }

        @Override
        public boolean setComposingRegion(int start, int end) {
            return true;
        }

        @Override
        public boolean deleteSurroundingText(int before, int after) {
            if (!composing.isEmpty()) {
                // IME is shrinking its own word: handled by the next setComposingText.
                int n = Math.min(before, composing.length());
                composing = composing.substring(0, composing.length() - n);
                before -= n;
                for (int i = 0; i < n; i++) sink.tapKey(KeyMap.VK_BACK);
            }
            for (int i = 0; i < before; i++) sink.tapKey(KeyMap.VK_BACK);
            for (int i = 0; i < after; i++) sink.tapKey(KeyMap.VK_DELETE);
            return true;
        }

        @Override
        public boolean deleteSurroundingTextInCodePoints(int before, int after) {
            return deleteSurroundingText(before, after);
        }

        @Override
        public CharSequence getTextBeforeCursor(int n, int flags) {
            return composing;
        }

        @Override
        public CharSequence getTextAfterCursor(int n, int flags) {
            return "";
        }

        @Override
        public boolean sendKeyEvent(KeyEvent ev) {
            int vk = KeyMap.vk(ev.getKeyCode());
            if (vk == 0) {
                int uc = ev.getUnicodeChar();
                if (ev.getAction() == KeyEvent.ACTION_DOWN && uc > 0) sink.typeText(new String(Character.toChars(uc)));
                return true;
            }
            if (ev.getAction() == KeyEvent.ACTION_DOWN) sink.tapKey(vk);
            return true;
        }

        @Override
        public boolean performEditorAction(int actionCode) {
            sink.tapKey(KeyMap.VK_RETURN);
            return true;
        }
    }
}
