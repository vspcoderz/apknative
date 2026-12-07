package android.view;
public class MotionEvent {
    public static final int ACTION_DOWN = 0;
    public static final int ACTION_UP = 1;
    public static final int ACTION_MOVE = 2;
    private float x, y;
    private int action;
    public float getX() { return x; }
    public float getY() { return y; }
    public int getAction() { return action; }
    public int getActionMasked() { return action; }
}
