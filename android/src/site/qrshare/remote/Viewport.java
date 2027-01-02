package site.qrshare.remote;

import android.graphics.Matrix;
import android.graphics.RectF;

/** Fit-to-screen + pinch zoom/pan of the remote picture inside the TextureView. */
final class Viewport {
    int viewW = 1, viewH = 1;
    int videoW = 16, videoH = 9;
    float zoom = 1f, panX = 0f, panY = 0f;
    static final float MAX_ZOOM = 5f;

    /** While the keyboard is open only a strip of the screen is left, so it shows the place being typed at. */
    boolean typing;
    /** Share of the PC's width that fits across that strip; pinching changes it. */
    float typeShare = 0.65f;
    static final float MIN_SHARE = 0.12f;
    private float keptZoom = 1f, keptPanX, keptPanY;

    private final RectF rect = new RectF();

    RectF rect() {
        float fit = Math.min(viewW / (float) videoW, viewH / (float) videoH);
        float w = videoW * fit * zoom;
        float h = videoH * fit * zoom;
        clampPan(w, h);
        float left = (viewW - w) / 2f + panX;
        float top = (viewH - h) / 2f + panY;
        rect.set(left, top, left + w, top + h);
        return rect;
    }

    private void clampPan(float w, float h) {
        float mx = Math.max(0f, (w - viewW) / 2f);
        float my = Math.max(0f, (h - viewH) / 2f);
        panX = Math.max(-mx, Math.min(mx, panX));
        panY = Math.max(-my, Math.min(my, panY));
    }

    void zoomAt(float factor, float fx, float fy) {
        RectF r = rect();
        float u = (fx - r.left) / Math.max(1f, r.width());
        float v = (fy - r.top) / Math.max(1f, r.height());
        float fit = Math.min(viewW / (float) videoW, viewH / (float) videoH);
        float fill = viewW / (videoW * fit); // zoom at which the picture is exactly as wide as the view
        float nz = Math.max(1f, Math.min(typing ? Math.max(1f, fill / MIN_SHARE) : MAX_ZOOM, zoom * factor));
        if (typing) typeShare = fill / nz;
        float w = videoW * fit * nz;
        float h = videoH * fit * nz;
        float left = fx - u * w;
        float top = fy - v * h;
        zoom = nz;
        panX = left - (viewW - w) / 2f;
        panY = top - (viewH - h) / 2f;
        clampPan(w, h);
    }

    void panBy(float dx, float dy) {
        panX += dx;
        panY += dy;
        rect();
    }

    void startTyping(float cx, float cy) {
        if (!typing) {
            typing = true;
            keptZoom = zoom;
            keptPanX = panX;
            keptPanY = panY;
        }
        centerTyping(cx, cy);
    }

    /** Applies `typeShare` to the current size of the view, with the PC's pointer in the middle. */
    void centerTyping(float cx, float cy) {
        float fit = Math.min(viewW / (float) videoW, viewH / (float) videoH);
        zoom = Math.max(1f, viewW / (videoW * fit * Math.max(MIN_SHARE, typeShare)));
        panX = (0.5f - cx) * videoW * fit * zoom;
        panY = (0.5f - cy) * videoH * fit * zoom;
        rect();
    }

    void stopTyping() {
        if (!typing) return;
        typing = false;
        zoom = keptZoom;
        panX = keptPanX;
        panY = keptPanY;
    }

    void reset() {
        zoom = 1f;
        panX = panY = 0f;
    }

    /** Pans so the host cursor (normalized) stays inside the visible area when zoomed. */
    void follow(float cx, float cy) {
        if (zoom <= 1.001f) return;
        RectF r = rect();
        float px = r.left + cx * r.width();
        float py = r.top + cy * r.height();
        // The strip above the keyboard is low: keep a line or two visible on both sides of the pointer.
        float mx = viewW * 0.12f, my = viewH * (typing ? 0.3f : 0.12f);
        if (px < mx) panX += mx - px;
        else if (px > viewW - mx) panX -= px - (viewW - mx);
        if (py < my) panY += my - py;
        else if (py > viewH - my) panY -= py - (viewH - my);
        rect();
    }

    Matrix matrix(Matrix m) {
        RectF r = rect();
        m.reset();
        m.setScale(r.width() / viewW, r.height() / viewH);
        m.postTranslate(r.left, r.top);
        return m;
    }
}
