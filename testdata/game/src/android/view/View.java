package android.view;
import android.content.Context;
import android.graphics.Canvas;
public class View {
    public View() {}
    public View(Context c) {}
    public int getWidth() { return 0; }
    public int getHeight() { return 0; }
    public int getLeft() { return 0; }
    public int getTop() { return 0; }
    public int getRight() { return 0; }
    public int getBottom() { return 0; }
    public void invalidate() {}
    public void onDraw(Canvas c) {}
    public boolean onTouchEvent(MotionEvent e) { return false; }
}
