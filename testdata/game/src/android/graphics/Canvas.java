package android.graphics;
public class Canvas {
    public void drawRect(float l, float t, float r, float b, Paint p) {}
    public void drawRect(RectF r, Paint p) {}
    public void drawCircle(float x, float y, float radius, Paint p) {}
    public void drawLine(float x1, float y1, float x2, float y2, Paint p) {}
    public void drawColor(int c) {}
    public void drawText(String text, float x, float y, Paint p) {}
    public void drawBitmap(Bitmap b, float x, float y, Paint p) {}
    public void drawPath(Path pth, Paint p) {}
    public int save() { return 0; }
    public void restore() {}
    public void translate(float dx, float dy) {}
    public void scale(float sx, float sy) {}
    public int getWidth() { return 0; }
    public int getHeight() { return 0; }
}
