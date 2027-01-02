package site.qrshare.remote;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.SharedPreferences;
import android.graphics.Color;
import android.graphics.Matrix;
import android.graphics.Rect;
import android.graphics.SurfaceTexture;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.net.ConnectivityManager;
import android.net.Network;
import android.net.wifi.WifiManager;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.view.Gravity;
import android.view.HapticFeedbackConstants;
import android.view.InputDevice;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.Menu;
import android.view.MotionEvent;
import android.view.Surface;
import android.view.TextureView;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.view.inputmethod.InputMethodManager;
import android.widget.Button;
import android.widget.FrameLayout;
import android.widget.HorizontalScrollView;
import android.widget.LinearLayout;
import android.widget.PopupMenu;
import android.widget.ProgressBar;
import android.widget.TextView;
import android.widget.Toast;

import org.json.JSONArray;
import org.json.JSONObject;

import java.util.ArrayList;
import java.util.List;

public class RemoteActivity extends Activity implements Native.Listener, InputView.Sink, VideoDecoder.Host {
    static final String EXTRA_ID = "id", EXTRA_PASS = "pass", EXTRA_SERVER = "server", EXTRA_PRESET = "preset", EXTRA_REPORT = "report";

    private final Handler ui = new Handler(Looper.getMainLooper());
    private final Viewport vp = new Viewport();
    private final Matrix matrix = new Matrix();

    private volatile long handle;
    private volatile boolean destroyed;
    private boolean connected;
    private String id9, pass, server;
    private int preset;
    private int activeMonitor;
    private final List<String> monitorNames = new ArrayList<>();
    private final List<Integer> monitorIdx = new ArrayList<>();
    private String hostName = "";
    private String linkLabel = "";

    private VideoDecoder decoder;
    private SurfaceTexture surfaceTexture;
    private FrameLayout root, videoBox;
    private TextureView texture;
    private InputView input;
    private LinearLayout overlay;
    private ProgressBar spinner;
    private TextView statusText, statsText;
    private Button retryBtn, backBtn;
    private LinearLayout toolbar;
    private HorizontalScrollView toolbarScroll;
    private LinearLayout keyBar, moreKeys;
    private TextView moreBtn;
    private TextView handleBtn, kbFab;
    private Button modeBtn;
    private View help;

    private boolean keyboardOn;
    private int imeHeight;
    /** Width taken by the navigation bar on either side; it comes back whenever the keyboard opens. */
    private int navLeft, navRight;
    private long lastBack;
    private WifiManager.MulticastLock mlock;

    // ---- staying connected: phones change between Wi-Fi and mobile data all the time
    private static final int MAX_RETRIES = 6;
    private boolean everConnected;
    private int retries, silentSeconds;
    private boolean networkChanged, online = true;
    private Network network;
    private ConnectivityManager.NetworkCallback networkCallback;
    private TextView weakBar, blockBar;
    private final Runnable retryNow = this::connect;

    // sticky modifiers from the key bar: 0 off, 1 armed (next key), 2 locked
    private final int[] modVk = {KeyMap.VK_LCONTROL, KeyMap.VK_LMENU, KeyMap.VK_LSHIFT, KeyMap.VK_LWIN};
    private final int[] modState = new int[4];
    private final TextView[] modViews = new TextView[4];

    private static final int BAR_DP = 40;
    private static final int KEY = 0xFF3A3D45, KEY_MOD = 0xFF2B3F5E, KEY_EDIT = 0xFF2C4A3C, KEY_HIDE = 0xFF5B3A2C, KEY_ON = 0xFF0A84FF;

    private SharedPreferences prefs;

    private int dp(float v) {
        return Math.round(v * getResources().getDisplayMetrics().density);
    }

    // ================================================================ lifecycle

    @Override
    protected void onCreate(Bundle b) {
        super.onCreate(b);
        Diag.open(this);
        prefs = getSharedPreferences("qrshare", MODE_PRIVATE);
        vp.typeShare = prefs.getFloat("typeShare", vp.typeShare);
        id9 = getIntent().getStringExtra(EXTRA_ID);
        pass = getIntent().getStringExtra(EXTRA_PASS);
        server = getIntent().getStringExtra(EXTRA_SERVER);
        if (server == null) server = "";
        preset = getIntent().getIntExtra(EXTRA_PRESET, 0);

        Window w = getWindow();
        w.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        if (Build.VERSION.SDK_INT >= 28) {
            WindowManager.LayoutParams lp = w.getAttributes();
            lp.layoutInDisplayCutoutMode = WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES;
            w.setAttributes(lp);
        }

        buildUi();
        setContentView(root);
        immersive();

        decoder = new VideoDecoder(this);
        try {
            WifiManager wm = (WifiManager) getApplicationContext().getSystemService(Context.WIFI_SERVICE);
            if (wm != null) {
                mlock = wm.createMulticastLock("qrshare");
                mlock.setReferenceCounted(false);
                mlock.acquire();
            }
        } catch (Exception ignored) {
        }
        watchNetwork();
        connect();
        String report = getIntent().getStringExtra(EXTRA_REPORT);
        if (report != null && report.contains(":")) startReporter(report);
        else if (!prefs.getBoolean("helpSeen", false)) showHelp();
    }

    @Override
    protected void onResume() {
        super.onResume();
        immersive();
        if (handle != 0) Native.requestKeyframe(handle);
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (hasFocus) immersive();
    }

    @Override
    protected void onDestroy() {
        destroyed = true;
        Diag.log("closed");
        ui.removeCallbacks(retryNow);
        if (networkCallback != null) try {
            ((ConnectivityManager) getSystemService(CONNECTIVITY_SERVICE)).unregisterNetworkCallback(networkCallback);
        } catch (Exception ignored) {
        }
        long h = handle;
        handle = 0;
        if (h != 0) Native.release(h);
        decoder.quit();
        if (mlock != null) try {
            mlock.release();
        } catch (Exception ignored) {
        }
        super.onDestroy();
    }

    @Override
    public void onBackPressed() {
        if (help != null) {
            dismissHelp();
            return;
        }
        if (moreKeys.getVisibility() == View.VISIBLE) {
            showMoreKeys(false);
            layoutForKeyboard();
            return;
        }
        if (keyboardOn) {
            setKeyboard(false);
            return;
        }
        if (toolbarScroll.getVisibility() == View.VISIBLE) {
            showToolbar(false);
            return;
        }
        long now = SystemClock.uptimeMillis();
        if (!connected || now - lastBack < 2000) {
            finish();
        } else {
            lastBack = now;
            Toast.makeText(this, L.t("Bấm Quay lại lần nữa để ngắt kết nối", "Press Back again to disconnect"), Toast.LENGTH_SHORT).show();
        }
    }

    private void immersive() {
        Window w = getWindow();
        if (Build.VERSION.SDK_INT >= 30) {
            w.setDecorFitsSystemWindows(false);
            WindowInsetsController c = w.getInsetsController();
            if (c != null) {
                c.hide(WindowInsets.Type.statusBars() | WindowInsets.Type.navigationBars());
                c.setSystemBarsBehavior(WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE);
            }
        } else {
            w.getDecorView().setSystemUiVisibility(View.SYSTEM_UI_FLAG_LAYOUT_STABLE
                    | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                    | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION | View.SYSTEM_UI_FLAG_FULLSCREEN
                    | View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY);
        }
    }

    // ================================================================ connection

    private void connect() {
        long old = handle;
        handle = 0;
        if (old != 0) Native.release(old);
        connected = false;
        ui.removeCallbacks(retryNow);
        silentSeconds = 0;
        networkChanged = false;
        weakBar.setVisibility(View.GONE);
        showOverlay(true, retries > 0 ? retryText() : L.t("Đang kết nối tới ", "Connecting to ") + L.formatId(id9) + "...", false);
        preset = Math.max(0, Math.min(L.PRESETS.length - 1, preset));
        int[] p = L.PRESETS[preset];
        String dev = (Build.MANUFACTURER + " " + Build.MODEL).trim();
        handle = Native.connect(id9, pass, server, dev, L.width(preset), p[1], p[2], L.EN, this);
    }

    @Override
    public void onStatus(final int state, final String msg) {
        lastStatus = state + ":" + msg;
        Diag.log("status " + lastStatus);
        ui.post(() -> {
            if (destroyed) return;
            if (state == Native.STATE_CONNECTING) {
                showOverlay(true, retries > 0 ? retryText() : msg, false);
            } else if ((state == Native.STATE_LOST || state == Native.STATE_ERROR) && everConnected && retries < MAX_RETRIES) {
                retry(retries == 0 ? 200 : 2500);
            } else {
                connected = false;
                retries = 0;
                setKeyboard(false);
                showOverlay(true, msg, true);
            }
        });
    }

    @Override
    public void onConnected(final String host, final String link, final boolean local) {
        ui.post(() -> {
            if (destroyed) return;
            connected = true;
            Diag.log("connected " + link + (local ? " same network" : " internet"));
            boolean again = everConnected;
            everConnected = true;
            hostName = host == null ? "" : host;
            linkLabel = link == null ? "" : link;
            showOverlay(false, "", false);
            layoutForKeyboard();
            saveRecent();
            if (!again) Toast.makeText(this, L.t("Đã kết nối ", "Connected to ") + hostName + " • " + linkLabel, Toast.LENGTH_SHORT).show();
        });
    }

    @Override
    public void onFrame(byte[] data, int w, int h, boolean key) {
        decoder.submit(data, w, h, key);
    }

    @Override
    public void onServerInfo(final String json) {
        ui.post(() -> {
            try {
                JSONObject o = new JSONObject(json);
                hostName = o.optString("host_name", hostName);
                activeMonitor = o.optInt("active_monitor", 0);
                showBlocked(o.optBoolean("blocked") ? L.t("Máy tính đang ở màn hình khoá hoặc hộp xin quyền Admin, chỉ bấm được trực tiếp trên máy đó.",
                        "The PC shows its lock screen or an admin prompt, which can only be clicked on the PC itself.")
                        : o.optBoolean("needs_admin") ? L.t("Chuột và phím đang bị Windows chặn vì cửa sổ này chạy quyền Admin. Bật quyền Admin trong cài đặt QR Share trên máy tính.",
                        "Windows blocks mouse and keys because this window runs as administrator. Turn on administrator rights in QR Share's settings on the PC.")
                        : null);
                JSONArray arr = o.optJSONArray("monitors");
                monitorNames.clear();
                monitorIdx.clear();
                if (arr != null) {
                    for (int i = 0; i < arr.length(); i++) {
                        JSONObject m = arr.getJSONObject(i);
                        int idx = m.optInt("index", i);
                        String nm = L.t("Màn hình ", "Screen ") + (i + 1) + "  (" + m.optInt("width") + "×" + m.optInt("height") + ")"
                                + (m.optBoolean("primary") ? L.t(" • chính", " • main") : "");
                        monitorIdx.add(idx);
                        monitorNames.add(nm);
                    }
                }
            } catch (Exception ignored) {
            }
        });
    }

    /** Says why the PC ignores the mouse, null = it does not. */
    private void showBlocked(String why) {
        boolean show = why != null;
        if (show == (blockBar.getVisibility() == View.VISIBLE) && (!show || why.contentEquals(blockBar.getText()))) return;
        Diag.log(show ? "PC blocks input" : "PC accepts input again");
        if (show) blockBar.setText(why);
        blockBar.setVisibility(show ? View.VISIBLE : View.GONE);
    }

    @Override
    public void onClipboard(final String text) {
        ui.post(() -> {
            ClipboardManager cm = (ClipboardManager) getSystemService(CLIPBOARD_SERVICE);
            if (cm != null) cm.setPrimaryClip(ClipData.newPlainText("QR Share", text));
            Toast.makeText(this, L.t("Đã chép chữ từ máy tính vào điện thoại", "Copied the PC's text to this phone"), Toast.LENGTH_SHORT).show();
        });
    }

    @Override
    public void onStats(final int fps, final int kbps, final int ping) {
        lastStats = fps + "fps " + kbps + "kbps " + ping + "ms";
        ui.post(() -> {
            long h = handle;
            if (!destroyed && h != 0) Diag.tick(lastStats + " " + linkLabel + (connected ? "" : " NOT CONNECTED")
                    + (keyboardOn ? " keyboard" : "") + (input.touchpad ? "" : " direct"), kbps, Native.unconfirmed(h));
            checkLine(kbps);
        });
        ui.post(() -> statsText.setText(fps + " fps · " + ping + " ms · " + String.format(java.util.Locale.US, "%.1f", kbps / 1000f) + " Mbps · " + linkLabel));
    }

    private String retryText() {
        return L.t("Mạng bị ngắt, đang tự nối lại", "Connection lost, reconnecting") + " (" + retries + "/" + MAX_RETRIES + ")...";
    }

    private void retry(long delay) {
        connected = false;
        ui.removeCallbacks(retryNow);
        if (!online) {
            // Trying without a network only wastes attempts; onAvailable goes on from here.
            retries = Math.max(retries, 1);
            silentSeconds = 0;
            weakBar.setVisibility(View.GONE);
            showOverlay(true, L.t("Điện thoại đang mất mạng. Có mạng lại sẽ tự nối tiếp...", "This phone is offline. It will reconnect as soon as the network is back..."), false);
            return;
        }
        retries++;
        showOverlay(true, retryText(), false);
        ui.postDelayed(retryNow, delay);
    }

    /** Every second. The PC sends something at least once per second, so silence means the line is gone. */
    private void checkLine(int kbps) {
        if (destroyed || !connected) return;
        if (kbps > 0) {
            silentSeconds = 0;
            networkChanged = false;
            retries = 0;
            weakBar.setVisibility(View.GONE);
            return;
        }
        silentSeconds++;
        if (silentSeconds >= 2) weakBar.setVisibility(View.VISIBLE);
        // After a change of network the old path never comes back; otherwise give it a little longer.
        if (silentSeconds >= (networkChanged ? 2 : 6)) retry(0);
    }

    private void watchNetwork() {
        ConnectivityManager cm = (ConnectivityManager) getSystemService(CONNECTIVITY_SERVICE);
        if (cm == null) return;
        networkCallback = new ConnectivityManager.NetworkCallback() {
            @Override
            public void onLost(Network n) {
                Diag.log("network lost");
                ui.post(() -> online = false);
            }

            @Override
            public void onAvailable(final Network n) {
                Diag.log("network " + n);
                ui.post(() -> {
                    online = true;
                    networkChanged = network != null && !network.equals(n);
                    network = n;
                    if (destroyed) return;
                    // Already waiting for the next attempt: now is a good moment.
                    if (!connected && everConnected && retries > 0) {
                        ui.removeCallbacks(retryNow);
                        ui.postDelayed(retryNow, 600);
                    }
                });
            }
        };
        try {
            cm.registerDefaultNetworkCallback(networkCallback);
        } catch (Exception e) {
            networkCallback = null;
        }
    }

    // VideoDecoder.Host
    @Override
    public void requestKeyframe() {
        long h = handle;
        if (h != 0) Native.requestKeyframe(h);
    }

    @Override
    public void onTooLarge() {
        VideoDecoder.limitTo1080();
        ui.post(() -> {
            if (destroyed) return;
            if (L.PRESETS[preset][0] > 1920) preset = 0; // automatic, now capped at 1080p
            sendConfig();
            Toast.makeText(this, L.t("Điện thoại giải mã 4K không kịp, đã chuyển về 1080p", "This phone cannot keep up with 4K, switched to 1080p"), Toast.LENGTH_LONG).show();
        });
    }

    @Override
    public void onVideoSize(final int w, final int h) {
        SurfaceTexture st = surfaceTexture;
        if (st != null) st.setDefaultBufferSize(w, h);
        ui.post(() -> {
            if (vp.videoW != w || vp.videoH != h) {
                vp.videoW = w;
                vp.videoH = h;
                if (vp.typing) vp.centerTyping(input.curX, input.curY);
                applyViewport();
            }
        });
    }

    // ---- self-test reporter (test builds only): UDP text lines to the PC every second
    private volatile String lastStatus = "", lastStats = "";

    private void startReporter(final String target) {
        Thread t = new Thread(() -> {
            try (java.net.DatagramSocket ds = new java.net.DatagramSocket()) {
                String[] hp = target.split(":");
                java.net.InetAddress addr = java.net.InetAddress.getByName(hp[0]);
                int port = Integer.parseInt(hp[1]);
                while (!destroyed) {
                    String line = "connected=" + connected + " host='" + hostName + "' link='" + linkLabel + "' video="
                            + vp.videoW + "x" + vp.videoH + " rendered=" + VideoDecoder.rendered + " stats='" + lastStats
                            + "' status='" + lastStatus + "' monitors=" + monitorNames.size() + " ime=" + imeHeight;
                    android.util.Log.i("QRSTEST", line);
                    byte[] b = line.getBytes("UTF-8");
                    ds.send(new java.net.DatagramPacket(b, b.length, addr, port));
                    Thread.sleep(1000);
                }
            } catch (Exception ignored) {
            }
        }, "qrs-report");
        t.setDaemon(true);
        t.start();
    }

    private void saveRecent() {
        try {
            JSONArray arr = new JSONArray(prefs.getString("recent", "[]"));
            JSONArray out = new JSONArray();
            JSONObject me = new JSONObject();
            me.put("id", id9);
            me.put("name", hostName);
            boolean remember = prefs.getBoolean("rememberPass", true);
            me.put("pass", remember ? pass : "");
            me.put("t", System.currentTimeMillis());
            out.put(me);
            for (int i = 0; i < arr.length() && out.length() < 8; i++) {
                JSONObject o = arr.getJSONObject(i);
                if (!id9.equals(o.optString("id"))) out.put(o);
            }
            prefs.edit().putString("recent", out.toString()).apply();
        } catch (Exception ignored) {
        }
    }

    // ================================================================ InputView.Sink

    @Override
    public Viewport viewport() {
        return vp;
    }

    private static int norm(float v) {
        return Math.round(v * 65535f);
    }

    @Override
    public void move(float nx, float ny) {
        long h = handle;
        if (h != 0 && connected) {
            Diag.moves++;
            Native.mouseMove(h, norm(nx), norm(ny));
        }
    }

    @Override
    public void button(int btn, boolean down, float nx, float ny) {
        long h = handle;
        if (h != 0 && connected) {
            Diag.clicks++;
            Native.mouseButton(h, btn, down, norm(nx), norm(ny));
        }
    }

    @Override
    public void wheel(int dx, int dy) {
        long h = handle;
        if (h != 0 && connected) {
            Diag.wheels++;
            Native.mouseWheel(h, dx, dy);
        }
    }

    @Override
    public void onViewportChanged() {
        applyViewport();
    }

    private void sendKey(int vk, boolean up) {
        long h = handle;
        if (h != 0 && connected) {
            Diag.keys++;
            Native.key(h, vk, up, KeyMap.extended(vk));
        }
    }

    @Override
    public void keyDown(int vk) {
        sendKey(vk, false);
    }

    @Override
    public void keyUp(int vk) {
        sendKey(vk, true);
    }

    /** Tap a key with the sticky modifiers (then clear the one-shot ones). */
    @Override
    public void tapKey(int vk) {
        List<Integer> mods = activeMods();
        for (int m : mods) sendKey(m, false);
        sendKey(vk, false);
        sendKey(vk, true);
        for (int i = mods.size() - 1; i >= 0; i--) sendKey(mods.get(i), true);
        clearArmed();
    }

    @Override
    public void typeText(String text) {
        if (text.isEmpty()) return;
        if (anyMod() && text.length() == 1) {
            int vk = KeyMap.vkForChar(text.charAt(0));
            if (vk != 0) {
                tapKey(vk);
                return;
            }
        }
        long h = handle;
        if (h != 0 && connected) Native.text(h, text);
        clearArmed();
    }

    @Override
    public void toggleKeyboard() {
        setKeyboard(!keyboardOn);
    }

    private List<Integer> activeMods() {
        List<Integer> l = new ArrayList<>();
        for (int i = 0; i < 4; i++) if (modState[i] != 0) l.add(modVk[i]);
        return l;
    }

    private boolean anyMod() {
        for (int s : modState) if (s != 0) return true;
        return false;
    }

    private void clearArmed() {
        boolean changed = false;
        for (int i = 0; i < 4; i++) {
            if (modState[i] == 1) {
                modState[i] = 0;
                changed = true;
            }
        }
        if (changed) refreshMods();
    }

    /** Combo like Ctrl+C regardless of sticky state. */
    private void combo(int... vks) {
        for (int vk : vks) sendKey(vk, false);
        for (int i = vks.length - 1; i >= 0; i--) sendKey(vks[i], true);
        clearArmed();
    }

    // ================================================================ physical keyboard / mouse buttons

    @Override
    public boolean dispatchKeyEvent(KeyEvent e) {
        int src = e.getSource();
        if (e.getKeyCode() == KeyEvent.KEYCODE_BACK && (src & InputDevice.SOURCE_MOUSE) == InputDevice.SOURCE_MOUSE) {
            return true; // mouse right/back button is already sent as a click
        }
        if (connected && help == null) {
            InputDevice dev = e.getDevice();
            boolean physical = dev != null && !dev.isVirtual()
                    && e.getDeviceId() != KeyCharacterMap.VIRTUAL_KEYBOARD
                    && (src & InputDevice.SOURCE_KEYBOARD) == InputDevice.SOURCE_KEYBOARD
                    && dev.getKeyboardType() == InputDevice.KEYBOARD_TYPE_ALPHABETIC;
            if (physical) {
                int vk = KeyMap.vk(e.getKeyCode());
                if (vk != 0) {
                    if (e.getAction() == KeyEvent.ACTION_DOWN) {
                        if (anyMod() && e.getRepeatCount() == 0) tapKey(vk);
                        else sendKey(vk, false);
                    } else if (e.getAction() == KeyEvent.ACTION_UP) {
                        sendKey(vk, true);
                    }
                    return true;
                }
            }
        }
        return super.dispatchKeyEvent(e);
    }

    // ================================================================ UI

    private GradientDrawable pill(int color, float radiusDp) {
        GradientDrawable g = new GradientDrawable();
        g.setColor(color);
        g.setCornerRadius(dp(radiusDp));
        return g;
    }

    private void buildUi() {
        root = new FrameLayout(this);
        root.setBackgroundColor(Color.BLACK);

        videoBox = new FrameLayout(this);
        root.addView(videoBox, new FrameLayout.LayoutParams(-1, -1));

        texture = new TextureView(this);
        texture.setOpaque(true);
        texture.setSurfaceTextureListener(new TextureView.SurfaceTextureListener() {
            @Override
            public void onSurfaceTextureAvailable(SurfaceTexture st, int w, int h) {
                surfaceTexture = st;
                if (vp.videoW > 16) st.setDefaultBufferSize(vp.videoW, vp.videoH);
                decoder.setSurface(new Surface(st));
                applyViewport();
            }

            @Override
            public void onSurfaceTextureSizeChanged(SurfaceTexture st, int w, int h) {
                applyViewport();
            }

            @Override
            public boolean onSurfaceTextureDestroyed(SurfaceTexture st) {
                surfaceTexture = null;
                decoder.setSurface(null);
                return true;
            }

            @Override
            public void onSurfaceTextureUpdated(SurfaceTexture st) {
            }
        });
        videoBox.addView(texture, new FrameLayout.LayoutParams(-1, -1));

        input = new InputView(this, this);
        input.touchpad = prefs.getBoolean("touchpad", true);
        input.speed = prefs.getFloat("speed", 1.0f);
        videoBox.addView(input, new FrameLayout.LayoutParams(-1, -1));
        videoBox.addOnLayoutChangeListener((v, l, t, r, bt, ol, ot, or, ob) -> applyViewport());

        // --- "the line is weak" note
        weakBar = new TextView(this);
        weakBar.setText(L.t("Mạng chập chờn, đang chờ máy tính...", "Unstable network, waiting for the PC..."));
        weakBar.setTextColor(Color.WHITE);
        weakBar.setTextSize(14);
        weakBar.setBackground(pill(0xE0333336, 18));
        weakBar.setPadding(dp(16), dp(8), dp(16), dp(8));
        weakBar.setVisibility(View.GONE);
        FrameLayout.LayoutParams wb = new FrameLayout.LayoutParams(-2, -2, Gravity.BOTTOM | Gravity.CENTER_HORIZONTAL);
        wb.bottomMargin = dp(28);

        // --- "the PC ignores the mouse" note; touches go through it
        blockBar = new TextView(this);
        blockBar.setTextColor(Color.WHITE);
        blockBar.setTextSize(13);
        blockBar.setGravity(Gravity.CENTER);
        blockBar.setMaxWidth(dp(440));
        blockBar.setBackground(pill(0xE6B3261E, 14));
        blockBar.setPadding(dp(14), dp(8), dp(14), dp(8));
        blockBar.setVisibility(View.GONE);
        FrameLayout.LayoutParams bb = new FrameLayout.LayoutParams(-2, -2, Gravity.BOTTOM | Gravity.CENTER_HORIZONTAL);
        bb.bottomMargin = dp(76);

        // --- connecting / error overlay
        overlay = new LinearLayout(this);
        overlay.setOrientation(LinearLayout.VERTICAL);
        overlay.setGravity(Gravity.CENTER);
        overlay.setBackgroundColor(0xF0101014);
        overlay.setPadding(dp(32), dp(24), dp(32), dp(24));
        overlay.setClickable(true);
        spinner = new ProgressBar(this);
        overlay.addView(spinner, new LinearLayout.LayoutParams(dp(44), dp(44)));
        statusText = new TextView(this);
        statusText.setTextColor(Color.WHITE);
        statusText.setTextSize(16);
        statusText.setGravity(Gravity.CENTER);
        statusText.setPadding(0, dp(16), 0, dp(16));
        overlay.addView(statusText, new LinearLayout.LayoutParams(-2, -2));
        LinearLayout row = new LinearLayout(this);
        row.setGravity(Gravity.CENTER);
        retryBtn = flatButton(L.t("Thử lại", "Retry"), 0xFF0A84FF);
        retryBtn.setOnClickListener(v -> {
            retries = 0;
            connect();
        });
        backBtn = flatButton(L.t("Huỷ", "Cancel"), 0xFF3A3A3C);
        backBtn.setOnClickListener(v -> finish());
        row.addView(backBtn);
        LinearLayout.LayoutParams rp = new LinearLayout.LayoutParams(-2, -2);
        rp.leftMargin = dp(12);
        row.addView(retryBtn, rp);
        overlay.addView(row);
        root.addView(weakBar, wb);
        root.addView(blockBar, bb);
        root.addView(overlay, new FrameLayout.LayoutParams(-1, -1));

        // --- top handle + toolbar
        handleBtn = new TextView(this);
        handleBtn.setText("•••");
        handleBtn.setTextColor(0xCCFFFFFF);
        handleBtn.setTextSize(13);
        handleBtn.setGravity(Gravity.CENTER);
        handleBtn.setBackground(pill(0x66000000, 14));
        handleBtn.setOnClickListener(v -> showToolbar(toolbarScroll.getVisibility() != View.VISIBLE));
        FrameLayout.LayoutParams hp = new FrameLayout.LayoutParams(dp(64), dp(26), Gravity.TOP | Gravity.CENTER_HORIZONTAL);
        hp.topMargin = dp(4);
        root.addView(handleBtn, hp);

        toolbarScroll = new HorizontalScrollView(this);
        toolbarScroll.setHorizontalScrollBarEnabled(false);
        toolbarScroll.setBackgroundColor(0xE6141418);
        toolbar = new LinearLayout(this);
        toolbar.setOrientation(LinearLayout.HORIZONTAL);
        toolbar.setGravity(Gravity.CENTER_VERTICAL);
        toolbar.setPadding(dp(8), dp(6), dp(8), dp(6));
        toolbarScroll.addView(toolbar);
        buildToolbar();
        toolbarScroll.setVisibility(View.GONE);
        root.addView(toolbarScroll, new FrameLayout.LayoutParams(-1, -2, Gravity.TOP));

        // --- keyboard FAB
        kbFab = new TextView(this);
        kbFab.setText("⌨");
        kbFab.setTextColor(Color.WHITE);
        kbFab.setTextSize(20);
        kbFab.setGravity(Gravity.CENTER);
        kbFab.setBackground(pill(0x880A84FF, 24));
        kbFab.setOnClickListener(v -> toggleKeyboard());
        FrameLayout.LayoutParams fp = new FrameLayout.LayoutParams(dp(46), dp(46), Gravity.BOTTOM | Gravity.END);
        fp.rightMargin = dp(14);
        fp.bottomMargin = dp(14);
        root.addView(kbFab, fp);

        // --- keys above the phone's keyboard: one row that always fits, the rest behind "More"
        moreKeys = new LinearLayout(this);
        moreKeys.setOrientation(LinearLayout.VERTICAL);
        moreKeys.setBackgroundColor(0xF017181C);
        moreKeys.setClickable(true);
        keyBar = keyRow();
        keyBar.setBackgroundColor(0xFF17181C);
        keyBar.setClickable(true);
        buildKeys();
        moreKeys.setVisibility(View.GONE);
        keyBar.setVisibility(View.GONE);
        root.addView(moreKeys, new FrameLayout.LayoutParams(-1, -2, Gravity.BOTTOM));
        root.addView(keyBar, new FrameLayout.LayoutParams(-1, dp(BAR_DP), Gravity.BOTTOM));

        // --- keyboard height tracking (API 30+ insets, older: visible frame)
        root.setOnApplyWindowInsetsListener((v, insets) -> {
            if (Build.VERSION.SDK_INT >= 30) {
                int ime = insets.getInsets(WindowInsets.Type.ime()).bottom;
                // "IgnoringVisibility": we asked for a hidden bar, but the system shows it with the keyboard.
                android.graphics.Insets nav = insets.getInsetsIgnoringVisibility(WindowInsets.Type.navigationBars());
                boolean turned = nav.left != navLeft || nav.right != navRight;
                navLeft = nav.left;
                navRight = nav.right;
                if (ime != imeHeight) onImeHeight(ime);
                else if (turned) layoutForKeyboard();
            }
            return insets;
        });
        root.getViewTreeObserver().addOnGlobalLayoutListener(() -> {
            if (Build.VERSION.SDK_INT >= 30) return;
            Rect r = new Rect();
            root.getWindowVisibleDisplayFrame(r);
            int h = root.getRootView().getHeight();
            int ime = h - r.bottom;
            onImeHeight(ime > h * 0.15f ? ime : 0);
        });
    }

    private Button flatButton(String text, int color) {
        Button b = new Button(this);
        b.setText(text);
        b.setAllCaps(false);
        b.setTextColor(Color.WHITE);
        b.setTextSize(15);
        b.setBackground(pill(color, 12));
        b.setPadding(dp(22), dp(10), dp(22), dp(10));
        b.setMinWidth(0);
        b.setMinimumWidth(0);
        b.setMinHeight(0);
        b.setMinimumHeight(0);
        return b;
    }

    private Button toolButton(String text, View.OnClickListener l) {
        Button b = new Button(this);
        b.setText(text);
        b.setAllCaps(false);
        b.setTextColor(Color.WHITE);
        b.setTextSize(13);
        b.setBackground(pill(0xFF2C2C2E, 10));
        b.setPadding(dp(12), dp(6), dp(12), dp(6));
        b.setMinWidth(0);
        b.setMinimumWidth(0);
        b.setMinHeight(dp(36));
        b.setMinimumHeight(dp(36));
        b.setOnClickListener(l);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(-2, dp(36));
        lp.rightMargin = dp(6);
        toolbar.addView(b, lp);
        return b;
    }

    private void buildToolbar() {
        statsText = new TextView(this);
        statsText.setTextColor(0xFF8E8E93);
        statsText.setTextSize(11);
        statsText.setPadding(dp(4), 0, dp(10), 0);
        toolbar.addView(statsText);

        toolButton("⌨ " + L.t("Bàn phím", "Keyboard"), v -> {
            showToolbar(false);
            setKeyboard(true);
        });
        modeBtn = toolButton(modeLabel(), v -> {
            input.touchpad = !input.touchpad;
            prefs.edit().putBoolean("touchpad", input.touchpad).apply();
            modeBtn.setText(modeLabel());
            Toast.makeText(this, input.touchpad
                    ? L.t("Touchpad: rê 1 ngón di chuột, chạm = click", "Touchpad: drag to move, tap = click")
                    : L.t("Chạm trực tiếp: chạm đâu click đó", "Direct touch: tap where you want to click"), Toast.LENGTH_SHORT).show();
        });
        toolButton("⊞ Start", v -> special(Native.ACTION_WIN_KEY));
        toolButton("⇄ Alt+Tab", v -> special(Native.ACTION_ALT_TAB));
        toolButton("▭ Desktop", v -> special(Native.ACTION_SHOW_DESKTOP));
        toolButton("☰ Task Manager", v -> special(Native.ACTION_TASK_MANAGER));
        toolButton("🖥 " + L.t("Màn hình", "Screens"), this::monitorMenu);
        toolButton("◐ " + L.t("Chất lượng", "Quality"), this::qualityMenu);
        toolButton("⚡ " + L.t("Tốc độ chuột", "Pointer speed"), this::speedMenu);
        toolButton("⤢ " + L.t("Vừa màn hình", "Fit screen"), v -> {
            vp.reset();
            applyViewport();
        });
        toolButton("📋 " + L.t("Gửi chữ đã copy", "Send copied text"), v -> {
            ClipboardManager cm = (ClipboardManager) getSystemService(CLIPBOARD_SERVICE);
            CharSequence t = null;
            if (cm != null && cm.hasPrimaryClip() && cm.getPrimaryClip().getItemCount() > 0)
                t = cm.getPrimaryClip().getItemAt(0).coerceToText(this);
            if (t == null || t.length() == 0) {
                Toast.makeText(this, L.t("Điện thoại chưa copy chữ nào", "Nothing copied on this phone"), Toast.LENGTH_SHORT).show();
                return;
            }
            long h = handle;
            if (h != 0) Native.pushClipboard(h, t.toString());
            Toast.makeText(this, L.t("Đã gửi — bấm Ctrl+V trên máy tính để dán", "Sent — press Ctrl+V on the PC to paste"), Toast.LENGTH_SHORT).show();
        });
        toolButton("📥 " + L.t("Lấy chữ từ PC", "Get PC text"), v -> {
            long h = handle;
            if (h != 0) Native.pullClipboard(h);
        });
        toolButton("❔ " + L.t("Hướng dẫn", "Help"), v -> {
            showToolbar(false);
            showHelp();
        });
        toolButton("🔒 " + L.t("Khoá máy tính", "Lock PC"), v -> new AlertDialog.Builder(this)
                .setMessage(L.t("Khoá máy tính và ngắt kết nối?", "Lock the PC and disconnect?"))
                .setPositiveButton(L.t("Khoá", "Lock"), (d, w) -> special(Native.ACTION_LOCK_HOST))
                .setNegativeButton(L.t("Không", "No"), null).show());
        Button x = toolButton("✕ " + L.t("Ngắt", "Disconnect"), v -> finish());
        x.setBackground(pill(0xFFD70015, 10));
    }

    private String modeLabel() {
        return input.touchpad ? "🖱 Touchpad" : "👆 " + L.t("Chạm trực tiếp", "Direct touch");
    }

    private void special(int action) {
        long h = handle;
        if (h != 0 && connected) Native.special(h, action);
    }

    private void monitorMenu(View anchor) {
        if (monitorNames.size() <= 1) {
            Toast.makeText(this, L.t("Máy tính chỉ có 1 màn hình", "The PC has only one screen"), Toast.LENGTH_SHORT).show();
            return;
        }
        PopupMenu pm = new PopupMenu(this, anchor);
        for (int i = 0; i < monitorNames.size(); i++) {
            pm.getMenu().add(Menu.NONE, i, i, (monitorIdx.get(i) == activeMonitor ? "✓ " : "   ") + monitorNames.get(i));
        }
        pm.setOnMenuItemClickListener(item -> {
            activeMonitor = monitorIdx.get(item.getItemId());
            sendConfig();
            return true;
        });
        pm.show();
    }

    private void qualityMenu(View anchor) {
        PopupMenu pm = new PopupMenu(this, anchor);
        int at = 0;
        for (int i : L.PRESET_ORDER) {
            pm.getMenu().add(Menu.NONE, i, at++, (i == preset ? "✓ " : "   ") + L.presetLabel(i));
        }
        pm.setOnMenuItemClickListener(item -> {
            preset = item.getItemId();
            prefs.edit().putInt("preset", preset).apply();
            sendConfig();
            return true;
        });
        pm.show();
    }

    private void speedMenu(View anchor) {
        final float[] speeds = {0.6f, 1.0f, 1.5f, 2.2f};
        final String[] names = {L.t("Chậm", "Slow"), L.t("Vừa", "Normal"), L.t("Nhanh", "Fast"), L.t("Rất nhanh", "Very fast")};
        PopupMenu pm = new PopupMenu(this, anchor);
        for (int i = 0; i < speeds.length; i++) {
            pm.getMenu().add(Menu.NONE, i, i, (Math.abs(input.speed - speeds[i]) < 0.01f ? "✓ " : "   ") + names[i]);
        }
        pm.setOnMenuItemClickListener(item -> {
            input.speed = speeds[item.getItemId()];
            prefs.edit().putFloat("speed", input.speed).apply();
            return true;
        });
        pm.show();
    }

    private void sendConfig() {
        int[] p = L.PRESETS[preset];
        long h = handle;
        if (h != 0) Native.config(h, activeMonitor, L.width(preset), p[1], p[2]);
    }

    // --- keys above the keyboard
    private LinearLayout keyRow() {
        LinearLayout r = new LinearLayout(this);
        r.setOrientation(LinearLayout.HORIZONTAL);
        r.setPadding(dp(3), dp(4), dp(3), dp(4));
        return r;
    }

    private TextView keyView(LinearLayout parent, String label, int color) {
        TextView t = new TextView(this);
        t.setText(label);
        t.setTextColor(Color.WHITE);
        t.setTypeface(Typeface.DEFAULT_BOLD);
        t.setGravity(Gravity.CENTER);
        t.setMaxLines(1);
        t.setAutoSizeTextTypeUniformWithConfiguration(8, 14, 1, android.util.TypedValue.COMPLEX_UNIT_SP);
        t.setBackground(pill(color, 7));
        t.setPadding(dp(3), 0, dp(3), 0);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(0, -1, 1f);
        lp.setMargins(dp(2), 0, dp(2), 0);
        parent.addView(t, lp);
        return t;
    }

    /** Key with auto-repeat while held (arrows, backspace...). */
    private void repeatKey(LinearLayout parent, String label, final int vk) {
        TextView t = keyView(parent, label, KEY);
        final Runnable[] rep = new Runnable[1];
        t.setOnTouchListener((v, e) -> {
            switch (e.getActionMasked()) {
                case MotionEvent.ACTION_DOWN:
                    v.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP);
                    v.setAlpha(0.6f);
                    tapKey(vk);
                    rep[0] = new Runnable() {
                        @Override
                        public void run() {
                            tapKeyKeepMods(vk);
                            ui.postDelayed(this, 45);
                        }
                    };
                    ui.postDelayed(rep[0], 420);
                    return true;
                case MotionEvent.ACTION_UP:
                case MotionEvent.ACTION_CANCEL:
                    v.setAlpha(1f);
                    if (rep[0] != null) ui.removeCallbacks(rep[0]);
                    return true;
                default:
                    return true;
            }
        });
    }

    private void tapKeyKeepMods(int vk) {
        sendKey(vk, false);
        sendKey(vk, true);
    }

    private TextView simpleKey(LinearLayout parent, String label, int color, View.OnClickListener l) {
        TextView t = keyView(parent, label, color);
        t.setOnClickListener(v -> {
            v.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP);
            l.onClick(v);
        });
        return t;
    }

    private void buildKeys() {
        final int C = KeyMap.VK_LCONTROL, A = KeyMap.VK_LMENU, S = KeyMap.VK_LSHIFT, W = KeyMap.VK_LWIN;
        LinearLayout k = keyBar;
        simpleKey(k, L.t("▾ Ẩn", "▾ Hide"), KEY_HIDE, v -> setKeyboard(false));
        String[] modNames = {"Ctrl", "Alt", "Shift", "Win"};
        for (int i = 0; i < 4; i++) {
            final int idx = i;
            modViews[i] = simpleKey(k, modNames[i], KEY_MOD, v -> {
                modState[idx] = (modState[idx] + 1) % 3; // off -> armed -> locked -> off
                refreshMods();
            });
        }
        simpleKey(k, "Esc", KEY, v -> tapKey(KeyMap.VK_ESCAPE));
        simpleKey(k, "Tab", KEY, v -> tapKey(KeyMap.VK_TAB));
        repeatKey(k, "←", KeyMap.VK_LEFT);
        repeatKey(k, "↑", KeyMap.VK_UP);
        repeatKey(k, "↓", KeyMap.VK_DOWN);
        repeatKey(k, "→", KeyMap.VK_RIGHT);
        simpleKey(k, "Copy", KEY_EDIT, v -> combo(C, 'C'));
        simpleKey(k, L.t("Dán", "Paste"), KEY_EDIT, v -> combo(C, 'V'));
        moreBtn = simpleKey(k, L.t("Thêm…", "More…"), KEY, v -> {
            showMoreKeys(moreKeys.getVisibility() != View.VISIBLE);
            layoutForKeyboard();
        });

        LinearLayout r1 = keyRow(), r2 = keyRow();
        moreKeys.addView(r1, new LinearLayout.LayoutParams(-1, dp(BAR_DP)));
        moreKeys.addView(r2, new LinearLayout.LayoutParams(-1, dp(BAR_DP)));
        // The ••• handle would cover the text in the low strip, so the toolbar opens from here.
        simpleKey(r1, L.t("Công cụ", "Tools"), KEY_HIDE, v -> {
            showMoreKeys(false);
            layoutForKeyboard();
            showToolbar(toolbarScroll.getVisibility() != View.VISIBLE);
        });
        simpleKey(r1, "Enter", KEY, v -> tapKey(KeyMap.VK_RETURN));
        repeatKey(r1, "⌫", KeyMap.VK_BACK);
        repeatKey(r1, "Del", KeyMap.VK_DELETE);
        simpleKey(r1, "Home", KEY, v -> tapKey(KeyMap.VK_HOME));
        simpleKey(r1, "End", KEY, v -> tapKey(KeyMap.VK_END));
        repeatKey(r1, "PgUp", KeyMap.VK_PRIOR);
        repeatKey(r1, "PgDn", KeyMap.VK_NEXT);
        simpleKey(r1, L.t("Cắt", "Cut"), KEY_EDIT, v -> combo(C, 'X'));
        simpleKey(r1, L.t("Hoàn tác", "Undo"), KEY_EDIT, v -> combo(C, 'Z'));
        simpleKey(r1, L.t("Chọn hết", "Select all"), KEY_EDIT, v -> combo(C, 'A'));
        simpleKey(r1, L.t("Lưu", "Save"), KEY_EDIT, v -> combo(C, 'S'));
        simpleKey(r1, "Alt+Tab", KEY, v -> combo(A, KeyMap.VK_TAB));
        simpleKey(r1, "Alt+F4", KEY, v -> combo(A, KeyMap.VK_F1 + 3));
        simpleKey(r1, "PrtSc", KEY, v -> tapKey(KeyMap.VK_SNAPSHOT));
        for (int i = 0; i < 12; i++) {
            final int vk = KeyMap.VK_F1 + i;
            simpleKey(r2, "F" + (i + 1), KEY, v -> tapKey(vk));
        }
        simpleKey(r2, "Win+D", KEY, v -> combo(W, 'D'));
        simpleKey(r2, "Win+E", KEY, v -> combo(W, 'E'));
        simpleKey(r2, "Task Mgr", KEY, v -> combo(C, S, KeyMap.VK_ESCAPE));
    }

    private void showMoreKeys(boolean show) {
        moreKeys.setVisibility(show ? View.VISIBLE : View.GONE);
        moreBtn.setBackground(pill(show ? KEY_ON : KEY, 7));
    }

    private void refreshMods() {
        for (int i = 0; i < 4; i++) {
            TextView t = modViews[i];
            if (t == null) continue;
            int c = modState[i] == 0 ? KEY_MOD : modState[i] == 1 ? KEY_ON : 0xFF0040DD;
            t.setBackground(pill(c, 7));
            String base = i == 0 ? "Ctrl" : i == 1 ? "Alt" : i == 2 ? "Shift" : "Win";
            t.setText(modState[i] == 2 ? base + " 🔒" : base);
        }
    }

    // --- show/hide helpers
    private void showOverlay(boolean show, String msg, boolean error) {
        overlay.setVisibility(show ? View.VISIBLE : View.GONE);
        // While reconnecting the last picture stays visible behind the message.
        overlay.setBackgroundColor(everConnected && !error ? 0xA0101014 : 0xF0101014);
        statusText.setText(msg);
        spinner.setVisibility(error ? View.GONE : View.VISIBLE);
        retryBtn.setVisibility(error ? View.VISIBLE : View.GONE);
        backBtn.setText(error ? L.t("Quay lại", "Back") : L.t("Huỷ", "Cancel"));
        kbFab.setVisibility(show ? View.GONE : View.VISIBLE);
        if (show) showToolbar(false);
        else showHandle();
    }

    private void showToolbar(boolean show) {
        toolbarScroll.setVisibility(show ? View.VISIBLE : View.GONE);
        showHandle();
        if (show) {
            // tap outside closes it
            input.setOnFocusChangeListener(null);
        }
    }

    private void setKeyboard(boolean on) {
        keyboardOn = on;
        InputMethodManager imm = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
        if (on) {
            input.requestFocus();
            if (imm != null) imm.showSoftInput(input, 0);
            if (Build.VERSION.SDK_INT >= 30 && getWindow().getInsetsController() != null)
                getWindow().getInsetsController().show(WindowInsets.Type.ime());
        } else {
            if (imm != null) imm.hideSoftInputFromWindow(input.getWindowToken(), 0);
            clearMods();
        }
        layoutForKeyboard();
    }

    private void clearMods() {
        for (int i = 0; i < 4; i++) modState[i] = 0;
        refreshMods();
    }

    private void onImeHeight(int h) {
        if (h == imeHeight) return;
        boolean wasOpen = imeHeight > 0;
        imeHeight = h;
        if (wasOpen && h == 0 && keyboardOn) {
            // User closed the keyboard with the system gesture/back.
            keyboardOn = false;
            clearMods();
        }
        layoutForKeyboard();
    }

    private static void margins(View v, int left, int right, int bottom) {
        FrameLayout.LayoutParams lp = (FrameLayout.LayoutParams) v.getLayoutParams();
        if (lp.leftMargin == left && lp.rightMargin == right && lp.bottomMargin == bottom) return;
        lp.leftMargin = left;
        lp.rightMargin = right;
        lp.bottomMargin = bottom;
        v.setLayoutParams(lp);
    }

    private void layoutForKeyboard() {
        boolean bar = keyboardOn || imeHeight > 0;
        // The navigation bar comes back together with the keyboard, on the left or on the right
        // depending on how the phone is held: nothing may end up underneath it.
        int l = bar ? navLeft : 0, r = bar ? navRight : 0;
        int above = bar ? imeHeight + dp(BAR_DP) : 0;
        keyBar.setVisibility(bar && connected ? View.VISIBLE : View.GONE);
        keyBar.setPadding(l + dp(3), dp(4), r + dp(3), dp(4));
        margins(keyBar, 0, 0, imeHeight);
        if (!bar) showMoreKeys(false);
        moreKeys.setPadding(l, 0, r, 0);
        margins(moreKeys, 0, 0, above);
        // Small phones with a tall keyboard have less room than two full rows need.
        int rowH = root.getHeight() > 0 ? Math.min(dp(BAR_DP), (root.getHeight() - above) / 2) : dp(BAR_DP);
        for (int i = 0; i < moreKeys.getChildCount(); i++) {
            View row = moreKeys.getChildAt(i);
            if (row.getLayoutParams().height != rowH) {
                row.getLayoutParams().height = rowH;
                row.requestLayout();
            }
        }
        toolbarScroll.setPadding(l, 0, r, 0);
        kbFab.setVisibility(bar || overlay.getVisibility() == View.VISIBLE ? View.GONE : View.VISIBLE);
        showHandle();
        ((FrameLayout.LayoutParams) weakBar.getLayoutParams()).bottomMargin = above + dp(bar ? 8 : 28);
        ((FrameLayout.LayoutParams) blockBar.getLayoutParams()).bottomMargin = above + dp(bar ? 8 : 76);
        // "Reconnecting..." belongs above the keyboard, not behind it.
        margins(overlay, 0, 0, above);
        overlay.setPadding(dp(32), dp(bar ? 2 : 24), dp(32), dp(bar ? 2 : 24));
        statusText.setPadding(0, dp(bar ? 4 : 16), 0, dp(bar ? 4 : 16));
        // Also above the extra rows, so that the line being typed is never covered.
        margins(videoBox, l, r, above + (moreKeys.getVisibility() == View.VISIBLE ? 2 * rowH : 0));
        if (bar != vp.typing) {
            if (bar) {
                vp.startTyping(input.curX, input.curY);
            } else {
                vp.stopTyping();
                prefs.edit().putFloat("typeShare", vp.typeShare).apply();
            }
            // Drawn by applyViewport() once videoBox has its new size (the key bar always changes it).
        }
    }

    private void showHandle() {
        boolean hide = toolbarScroll.getVisibility() == View.VISIBLE || overlay.getVisibility() == View.VISIBLE
                || keyBar.getVisibility() == View.VISIBLE;
        handleBtn.setVisibility(hide ? View.GONE : View.VISIBLE);
    }

    private void applyViewport() {
        int w = texture.getWidth(), h = texture.getHeight();
        if (w <= 0 || h <= 0) return;
        boolean resized = vp.viewW != w || vp.viewH != h;
        vp.viewW = w;
        vp.viewH = h;
        if (vp.typing && resized) vp.centerTyping(input.curX, input.curY);
        else if (input.touchpad) vp.follow(input.curX, input.curY);
        texture.setTransform(vp.matrix(matrix));
        texture.invalidate();
    }

    // --- first-run help
    private void showHelp() {
        if (help != null) return;
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        box.setBackground(pill(0xF21C1C1E, 18));
        box.setPadding(dp(22), dp(18), dp(22), dp(16));
        TextView title = new TextView(this);
        title.setText(L.t("Cách điều khiển", "How to control"));
        title.setTextColor(Color.WHITE);
        title.setTextSize(18);
        title.setTypeface(Typeface.DEFAULT_BOLD);
        box.addView(title);
        TextView body = new TextView(this);
        body.setTextColor(0xFFE5E5EA);
        body.setTextSize(14);
        body.setLineSpacing(dp(3), 1f);
        body.setPadding(0, dp(10), 0, dp(14));
        body.setText(L.t(
                "🖱 Touchpad (mặc định)\n"
                        + "•  Rê 1 ngón: di chuột   •  Chạm: click trái\n"
                        + "•  Chạm 2 ngón: click phải   •  Giữ 1 ngón: click phải\n"
                        + "•  Chạm rồi chạm-giữ-kéo: kéo thả\n"
                        + "•  Kéo 2 ngón: cuộn   •  Chụm/mở 2 ngón: phóng to\n"
                        + "•  Chạm 3 ngón: bật/tắt bàn phím\n\n"
                        + "👆 Chạm trực tiếp: chạm đâu click đó, kéo 1 ngón = kéo thả.\n"
                        + "⌨ Mở bàn phím: hình tự phóng to quanh con chuột, chụm/mở 2 ngón để chỉnh cỡ. Nút Thêm… có F1–F12 và Công cụ.\n"
                        + "Ctrl/Alt/Shift/Win bấm 1 lần = giữ cho phím kế tiếp, bấm 2 lần = khoá.\n"
                        + "🖱⌨ Cắm/ghép chuột + bàn phím thật (Bluetooth/OTG) là dùng như ngồi trước máy tính.\n"
                        + "•••  ở mép trên: mở thanh công cụ (đổi chế độ, màn hình, chất lượng, ngắt).",
                "🖱 Touchpad (default)\n"
                        + "•  Drag 1 finger: move   •  Tap: left click\n"
                        + "•  Two-finger tap: right click   •  Long press: right click\n"
                        + "•  Tap, then tap-hold-drag: drag & drop\n"
                        + "•  Two-finger drag: scroll   •  Pinch: zoom\n"
                        + "•  Three-finger tap: toggle keyboard\n\n"
                        + "👆 Direct touch: tap where you click, drag = drag & drop.\n"
                        + "⌨ With the keyboard open the picture zooms in around the pointer; pinch to resize. More… has F1–F12 and Tools.\n"
                        + "Ctrl/Alt/Shift/Win: tap once = hold for the next key, twice = lock.\n"
                        + "🖱⌨ Plug in / pair a real mouse + keyboard (Bluetooth/OTG) and use it like sitting at the PC.\n"
                        + "•••  at the top: toolbar (mode, screens, quality, disconnect)."));
        box.addView(body);
        Button ok = flatButton(L.t("Đã hiểu", "Got it"), 0xFF0A84FF);
        ok.setOnClickListener(v -> dismissHelp());
        box.addView(ok, new LinearLayout.LayoutParams(-1, -2));
        android.widget.ScrollView sv = new android.widget.ScrollView(this);
        sv.addView(box);
        FrameLayout wrap = new FrameLayout(this);
        wrap.setBackgroundColor(0x99000000);
        wrap.setClickable(true);
        FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(Math.min(dp(560), getResources().getDisplayMetrics().widthPixels - dp(32)), -2, Gravity.CENTER);
        wrap.addView(sv, lp);
        help = wrap;
        root.addView(wrap, new FrameLayout.LayoutParams(-1, -1));
    }

    private void dismissHelp() {
        if (help == null) return;
        root.removeView(help);
        help = null;
        prefs.edit().putBoolean("helpSeen", true).apply();
    }
}
