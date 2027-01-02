package site.qrshare.remote;

/** JNI bridge to libqrshare_android.so (same remote engine as the Windows app). */
public final class Native {
    static {
        System.loadLibrary("qrshare_android");
    }

    public static final int STATE_CONNECTING = 0;
    public static final int STATE_CONNECTED = 1;
    public static final int STATE_DISCONNECTED = 2;
    public static final int STATE_ERROR = 3;
    /** The line went dead, worth trying again. */
    public static final int STATE_LOST = 4;
    /** Wrong password or turned away: asking again would not help. */
    public static final int STATE_REFUSED = 5;

    public static final int BTN_LEFT = 0, BTN_RIGHT = 1, BTN_MIDDLE = 2, BTN_X1 = 3, BTN_X2 = 4;

    public static final int ACTION_TASK_MANAGER = 1;
    public static final int ACTION_SHOW_DESKTOP = 2;
    public static final int ACTION_ALT_TAB = 3;
    public static final int ACTION_WIN_KEY = 4;
    public static final int ACTION_LOCK_HOST = 5;

    /** Called from the native worker thread. */
    public interface Listener {
        void onStatus(int state, String msg);
        void onConnected(String hostName, String link, boolean local);
        void onFrame(byte[] data, int w, int h, boolean key);
        void onServerInfo(String json);
        void onClipboard(String text);
        void onStats(int fps, int kbps, int pingMs);
    }

    private Native() {}

    public static native long connect(String id9, String password, String server, String deviceName,
                                      int maxWidth, int fps, int kbps, boolean english, Listener cb);
    public static native void release(long h);
    public static native void mouseMove(long h, int x, int y);
    public static native void mouseButton(long h, int button, boolean down, int x, int y);
    public static native void mouseWheel(long h, int dx, int dy);
    public static native void key(long h, int vk, boolean up, boolean extended);
    public static native void text(long h, String text);
    public static native void config(long h, int monitor, int maxWidth, int fps, int kbps);
    public static native void special(long h, int action);
    public static native void pushClipboard(long h, String text);
    public static native void pullClipboard(long h);
    public static native void requestKeyframe(long h);
    /** Clicks and keys the PC has not confirmed yet, -1 if unknown. */
    public static native int unconfirmed(long h);
    /** Returns "id9\npassword" (either part may be empty). */
    public static native String parseCredentials(String raw);
}
