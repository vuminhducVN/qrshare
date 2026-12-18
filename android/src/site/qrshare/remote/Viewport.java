package site.qrshare.remote;

import android.graphics.Matrix;
import android.graphics.RectF;

/** Fit-to-screen + pinch zoom/pan of the remote picture inside the TextureView. */
final class Viewport {
    int viewW = 1, viewH = 1;
    int videoW = 16, videoH = 9;
    float zoom = 1f, panX = 0f, panY = 0f;
    static final float MAX_ZOOM = 5f;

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
        float nz = Math.max(1f, Math.min(MAX_ZOOM, zoom * factor));
        float fit = Math.min(viewW / (float) videoW, viewH / (float) videoH);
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
        float mx = viewW * 0.12f, my = viewH * 0.12f;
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
