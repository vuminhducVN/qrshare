package site.qrshare.remote;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.ClipboardManager;
import android.content.Intent;
import android.content.SharedPreferences;
import android.graphics.Color;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.os.Build;
import android.os.Bundle;
import android.text.Editable;
import android.text.InputType;
import android.text.TextWatcher;
import android.view.Gravity;
import android.view.View;
import android.view.WindowManager;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputMethodManager;
import android.widget.Button;
import android.widget.CheckBox;
import android.widget.EditText;
import android.widget.HorizontalScrollView;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

import org.json.JSONArray;
import org.json.JSONObject;

public class MainActivity extends Activity {
    private static final int BLUE = 0xFF0071E3, TEXT = 0xFF1D1D1F, GREY = 0xFF86868B, BG = 0xFFF5F5F7;

    private SharedPreferences prefs;
    private EditText idEdit, passEdit, serverEdit;
    private CheckBox remember;
    private LinearLayout recentBox, presetRow;
    private int preset;
    private boolean formatting;

    private int dp(float v) {
        return Math.round(v * getResources().getDisplayMetrics().density);
    }

    private GradientDrawable round(int color, float r) {
        GradientDrawable g = new GradientDrawable();
        g.setColor(color);
        g.setCornerRadius(dp(r));
        return g;
    }

    private GradientDrawable field() {
        GradientDrawable g = round(0xFFF2F2F7, 12);
        g.setStroke(dp(1), 0xFFE5E5EA);
        return g;
    }

    @Override
    protected void onCreate(Bundle b) {
        super.onCreate(b);
        prefs = getSharedPreferences("qrshare", MODE_PRIVATE);
        preset = prefs.getInt("preset", 0);
        getWindow().setStatusBarColor(BG);
        if (Build.VERSION.SDK_INT >= 23) getWindow().getDecorView().setSystemUiVisibility(View.SYSTEM_UI_FLAG_LIGHT_STATUS_BAR);
        getWindow().setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE | WindowManager.LayoutParams.SOFT_INPUT_STATE_HIDDEN);

        ScrollView sv = new ScrollView(this);
        sv.setBackgroundColor(BG);
        sv.setFillViewport(true);
        LinearLayout col = new LinearLayout(this);
        col.setOrientation(LinearLayout.VERTICAL);
        col.setPadding(dp(20), dp(28), dp(20), dp(28));
        sv.addView(col);

        TextView title = text("QR Share Remote", 28, TEXT, true);
        col.addView(title);
        TextView sub = text(L.t("Điều khiển máy tính Windows từ điện thoại", "Control your Windows PC from your phone"), 15, GREY, false);
        sub.setPadding(0, dp(4), 0, dp(18));
        col.addView(sub);

        // --- connect card
        LinearLayout card = card();
        card.addView(label(L.t("ID máy tính", "PC ID")));
        idEdit = new EditText(this);
        idEdit.setHint("123 456 789");
        idEdit.setInputType(InputType.TYPE_CLASS_NUMBER);
        idEdit.setTextSize(26);
        idEdit.setTypeface(Typeface.create("sans-serif-medium", Typeface.NORMAL));
        idEdit.setLetterSpacing(0.06f);
        idEdit.setTextColor(TEXT);
        idEdit.setBackground(field());
        idEdit.setPadding(dp(14), dp(10), dp(14), dp(10));
        idEdit.setKeyListener(android.text.method.DigitsKeyListener.getInstance("0123456789 "));
        idEdit.addTextChangedListener(new TextWatcher() {
            public void beforeTextChanged(CharSequence s, int a, int c, int d) {}
            public void onTextChanged(CharSequence s, int a, int c, int d) {}
            public void afterTextChanged(Editable s) {
                if (formatting) return;
                formatting = true;
                String f = L.formatId(L.digitsOnly(s.toString()));
                if (!f.equals(s.toString())) {
                    s.replace(0, s.length(), f);
                }
                formatting = false;
                if (L.digitsOnly(f).length() == 9 && idEdit.hasFocus()) passEdit.requestFocus();
            }
        });
        card.addView(idEdit, new LinearLayout.LayoutParams(-1, -2));

        View gap = new View(this);
        card.addView(gap, new LinearLayout.LayoutParams(1, dp(12)));
        card.addView(label(L.t("Mật khẩu", "Password")));
        passEdit = new EditText(this);
        passEdit.setHint(L.t("Mật khẩu hiện trên máy tính", "Password shown on the PC"));
        passEdit.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD);
        passEdit.setTextSize(20);
        passEdit.setTextColor(TEXT);
        passEdit.setBackground(field());
        passEdit.setPadding(dp(14), dp(10), dp(14), dp(10));
        passEdit.setImeOptions(EditorInfo.IME_ACTION_GO);
        passEdit.setOnEditorActionListener((v, a, e) -> {
            go();
            return true;
        });
        card.addView(passEdit, new LinearLayout.LayoutParams(-1, -2));

        remember = new CheckBox(this);
        remember.setText(L.t("Nhớ mật khẩu trên điện thoại này", "Remember password on this phone"));
        remember.setTextColor(TEXT);
        remember.setChecked(prefs.getBoolean("rememberPass", true));
        remember.setOnCheckedChangeListener((v, c) -> prefs.edit().putBoolean("rememberPass", c).apply());
        LinearLayout.LayoutParams rlp = new LinearLayout.LayoutParams(-2, -2);
        rlp.topMargin = dp(6);
        card.addView(remember, rlp);

        LinearLayout btns = new LinearLayout(this);
        btns.setOrientation(LinearLayout.HORIZONTAL);
        Button paste = button(L.t("Dán", "Paste"), 0xFFE8E8ED, BLUE);
        paste.setOnClickListener(v -> pasteCreds());
        Button connect = button(L.t("Kết nối", "Connect"), BLUE, Color.WHITE);
        connect.setOnClickListener(v -> go());
        btns.addView(paste, new LinearLayout.LayoutParams(0, dp(50), 1f));
        LinearLayout.LayoutParams clp = new LinearLayout.LayoutParams(0, dp(50), 2f);
        clp.leftMargin = dp(10);
        btns.addView(connect, clp);
        LinearLayout.LayoutParams blp = new LinearLayout.LayoutParams(-1, -2);
        blp.topMargin = dp(12);
        card.addView(btns, blp);
        col.addView(card, cardLp());

        TextView hint = text(L.t("Trên máy tính: mở QR Share → tab Điều khiển để xem ID và mật khẩu. Cùng Wi-Fi hay khác mạng (4G) đều được.",
                "On the PC: open QR Share → Remote tab to see the ID and password. Works on the same Wi-Fi or over 4G."), 13, GREY, false);
        hint.setPadding(dp(6), dp(10), dp(6), dp(4));
        col.addView(hint);

        // --- quality
        TextView qh = section(L.t("Chất lượng hình", "Picture quality"));
        col.addView(qh);
        HorizontalScrollView hs = new HorizontalScrollView(this);
        hs.setHorizontalScrollBarEnabled(false);
        presetRow = new LinearLayout(this);
        hs.addView(presetRow);
        col.addView(hs);
        refreshPresets();

        // --- recent
        col.addView(section(L.t("Máy gần đây", "Recent PCs")));
        recentBox = new LinearLayout(this);
        recentBox.setOrientation(LinearLayout.VERTICAL);
        col.addView(recentBox);

        // --- advanced
        TextView adv = text(L.t("Nâng cao ▸", "Advanced ▸"), 14, BLUE, false);
        adv.setPadding(dp(6), dp(22), dp(6), dp(8));
        col.addView(adv);
        serverEdit = new EditText(this);
        serverEdit.setHint(L.t("Máy chủ riêng (tuỳ chọn), vd http://1.2.3.4:19500", "Own server (optional), e.g. http://1.2.3.4:19500"));
        serverEdit.setTextSize(14);
        serverEdit.setSingleLine(true);
        serverEdit.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI);
        serverEdit.setBackground(field());
        serverEdit.setPadding(dp(14), dp(10), dp(14), dp(10));
        serverEdit.setText(prefs.getString("server", ""));
        serverEdit.setVisibility(prefs.getString("server", "").isEmpty() ? View.GONE : View.VISIBLE);
        adv.setOnClickListener(v -> serverEdit.setVisibility(serverEdit.getVisibility() == View.VISIBLE ? View.GONE : View.VISIBLE));
        col.addView(serverEdit, new LinearLayout.LayoutParams(-1, -2));

        TextView foot = text("qrshare.site", 12, 0xFFAEAEB2, false);
        foot.setGravity(Gravity.CENTER);
        foot.setPadding(0, dp(26), 0, 0);
        col.addView(foot, new LinearLayout.LayoutParams(-1, -2));

        setContentView(sv);
        if (b == null) selfTest();
    }

    /** Test builds only (assets/selftest.txt = id, password, udp report host:port): auto-connect. */
    private void selfTest() {
        try (java.io.BufferedReader r = new java.io.BufferedReader(new java.io.InputStreamReader(getAssets().open("selftest.txt")))) {
            String id = r.readLine().trim(), pass = r.readLine().trim(), report = r.readLine().trim();
            Intent i = new Intent(this, RemoteActivity.class);
            i.putExtra(RemoteActivity.EXTRA_ID, id);
            i.putExtra(RemoteActivity.EXTRA_PASS, pass);
            i.putExtra(RemoteActivity.EXTRA_SERVER, "");
            i.putExtra(RemoteActivity.EXTRA_PRESET, preset);
            i.putExtra(RemoteActivity.EXTRA_REPORT, report);
            startActivity(i);
        } catch (Exception ignored) {
            // normal build: no self-test asset
        }
    }

    @Override
    protected void onResume() {
        super.onResume();
        refreshRecent();
    }

    // ---------------------------------------------------------------- actions

    private void go() {
        String id = L.digitsOnly(idEdit.getText().toString());
        String pass = passEdit.getText().toString().trim();
        if (id.length() != 9) {
            idEdit.setError(L.t("ID gồm 9 số", "The ID has 9 digits"));
            idEdit.requestFocus();
            return;
        }
        if (pass.isEmpty()) {
            passEdit.setError(L.t("Nhập mật khẩu", "Enter the password"));
            passEdit.requestFocus();
            return;
        }
        launch(id, pass);
    }

    private void launch(String id, String pass) {
        String server = serverEdit.getText().toString().trim();
        prefs.edit().putString("server", server).putString("lastId", id).apply();
        InputMethodManager imm = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
        if (imm != null) imm.hideSoftInputFromWindow(idEdit.getWindowToken(), 0);
        Intent i = new Intent(this, RemoteActivity.class);
        i.putExtra(RemoteActivity.EXTRA_ID, id);
        i.putExtra(RemoteActivity.EXTRA_PASS, pass);
        i.putExtra(RemoteActivity.EXTRA_SERVER, server);
        i.putExtra(RemoteActivity.EXTRA_PRESET, preset);
        startActivity(i);
    }

    private void pasteCreds() {
        ClipboardManager cm = (ClipboardManager) getSystemService(CLIPBOARD_SERVICE);
        CharSequence t = null;
        if (cm != null && cm.hasPrimaryClip() && cm.getPrimaryClip().getItemCount() > 0)
            t = cm.getPrimaryClip().getItemAt(0).coerceToText(this);
        if (t == null || t.length() == 0) {
            Toast.makeText(this, L.t("Chưa copy gì", "Clipboard is empty"), Toast.LENGTH_SHORT).show();
            return;
        }
        String[] parts = Native.parseCredentials(t.toString()).split("\n", -1);
        String id = parts.length > 0 ? parts[0] : "";
        String pass = parts.length > 1 ? parts[1] : "";
        if (id.isEmpty() && pass.isEmpty()) {
            Toast.makeText(this, L.t("Không thấy ID/mật khẩu trong chữ đã copy", "No ID/password found in the copied text"), Toast.LENGTH_SHORT).show();
            return;
        }
        if (!id.isEmpty()) idEdit.setText(L.formatId(id));
        if (!pass.isEmpty()) passEdit.setText(pass);
        if (id.length() == 9 && !pass.isEmpty()) go();
    }

    // ---------------------------------------------------------------- presets & recent

    private void refreshPresets() {
        presetRow.removeAllViews();
        for (int i = 0; i < L.PRESETS.length; i++) {
            final int idx = i;
            TextView c = text(L.presetShort(i), 14, i == preset ? Color.WHITE : TEXT, i == preset);
            c.setBackground(round(i == preset ? BLUE : Color.WHITE, 18));
            c.setPadding(dp(16), dp(8), dp(16), dp(8));
            c.setOnClickListener(v -> {
                preset = idx;
                prefs.edit().putInt("preset", preset).apply();
                refreshPresets();
                Toast.makeText(this, L.presetLabel(idx), Toast.LENGTH_SHORT).show();
            });
            LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(-2, -2);
            lp.rightMargin = dp(8);
            presetRow.addView(c, lp);
        }
    }

    private void refreshRecent() {
        recentBox.removeAllViews();
        JSONArray arr;
        try {
            arr = new JSONArray(prefs.getString("recent", "[]"));
        } catch (Exception e) {
            arr = new JSONArray();
        }
        if (arr.length() == 0) {
            TextView none = text(L.t("Chưa có. Máy đã kết nối sẽ hiện ở đây để bấm 1 lần là vào.",
                    "None yet. PCs you connect to show up here for one-tap access."), 13, GREY, false);
            none.setPadding(dp(6), 0, dp(6), 0);
            recentBox.addView(none);
            return;
        }
        if (idEdit.getText().length() == 0) {
            JSONObject first = arr.optJSONObject(0);
            if (first != null) {
                idEdit.setText(L.formatId(first.optString("id")));
                passEdit.setText(first.optString("pass"));
            }
        }
        for (int i = 0; i < arr.length(); i++) {
            final JSONObject o = arr.optJSONObject(i);
            if (o == null) continue;
            final String id = o.optString("id");
            final String pass = o.optString("pass");
            String name = o.optString("name");
            LinearLayout row = new LinearLayout(this);
            row.setOrientation(LinearLayout.HORIZONTAL);
            row.setGravity(Gravity.CENTER_VERTICAL);
            row.setBackground(round(Color.WHITE, 14));
            row.setPadding(dp(16), dp(12), dp(16), dp(12));
            TextView ic = text("🖥", 24, TEXT, false);
            row.addView(ic);
            LinearLayout t = new LinearLayout(this);
            t.setOrientation(LinearLayout.VERTICAL);
            t.setPadding(dp(12), 0, 0, 0);
            t.addView(text(name.isEmpty() ? L.t("Máy tính", "PC") : name, 16, TEXT, true));
            t.addView(text(L.formatId(id) + (pass.isEmpty() ? "" : "  •  " + L.t("đã nhớ mật khẩu", "password saved")), 13, GREY, false));
            row.addView(t, new LinearLayout.LayoutParams(0, -2, 1f));
            TextView go = text("›", 26, 0xFFC7C7CC, false);
            row.addView(go);
            row.setOnClickListener(v -> {
                if (!pass.isEmpty()) {
                    launch(id, pass);
                } else {
                    idEdit.setText(L.formatId(id));
                    passEdit.setText("");
                    passEdit.requestFocus();
                    InputMethodManager imm = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
                    if (imm != null) imm.showSoftInput(passEdit, 0);
                }
            });
            row.setOnLongClickListener(v -> {
                new AlertDialog.Builder(this)
                        .setMessage(L.t("Xoá máy này khỏi danh sách?", "Remove this PC from the list?"))
                        .setPositiveButton(L.t("Xoá", "Remove"), (d, w) -> removeRecent(id))
                        .setNegativeButton(L.t("Không", "No"), null).show();
                return true;
            });
            LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(-1, -2);
            lp.bottomMargin = dp(8);
            recentBox.addView(row, lp);
        }
    }

    private void removeRecent(String id) {
        try {
            JSONArray arr = new JSONArray(prefs.getString("recent", "[]"));
            JSONArray out = new JSONArray();
            for (int i = 0; i < arr.length(); i++) {
                JSONObject o = arr.getJSONObject(i);
                if (!id.equals(o.optString("id"))) out.put(o);
            }
            prefs.edit().putString("recent", out.toString()).apply();
        } catch (Exception ignored) {
        }
        refreshRecent();
    }

    // ---------------------------------------------------------------- view helpers

    private TextView text(String s, float sp, int color, boolean bold) {
        TextView t = new TextView(this);
        t.setText(s);
        t.setTextSize(sp);
        t.setTextColor(color);
        if (bold) t.setTypeface(Typeface.DEFAULT_BOLD);
        return t;
    }

    private TextView label(String s) {
        TextView t = text(s, 13, GREY, false);
        t.setPadding(dp(2), 0, 0, dp(6));
        return t;
    }

    private TextView section(String s) {
        TextView t = text(s, 13, GREY, true);
        t.setAllCaps(true);
        t.setLetterSpacing(0.04f);
        t.setPadding(dp(6), dp(22), dp(6), dp(8));
        return t;
    }

    private LinearLayout card() {
        LinearLayout c = new LinearLayout(this);
        c.setOrientation(LinearLayout.VERTICAL);
        c.setBackground(round(Color.WHITE, 18));
        c.setPadding(dp(18), dp(18), dp(18), dp(18));
        c.setElevation(dp(1));
        return c;
    }

    private LinearLayout.LayoutParams cardLp() {
        return new LinearLayout.LayoutParams(-1, -2);
    }

    private Button button(String s, int bg, int fg) {
        Button b = new Button(this);
        b.setText(s);
        b.setAllCaps(false);
        b.setTextSize(16);
        b.setTypeface(Typeface.DEFAULT_BOLD);
        b.setTextColor(fg);
        b.setBackground(round(bg, 12));
        b.setStateListAnimator(null);
        return b;
    }
}
