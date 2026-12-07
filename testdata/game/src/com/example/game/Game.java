package com.example.game;
import android.app.Activity;
import android.graphics.Canvas;
import android.graphics.Paint;
import android.graphics.Path;
import android.graphics.RectF;
import android.os.Bundle;
import android.view.MotionEvent;
import android.view.View;

public class Game extends Activity {
    static class BallView extends View {
        float x = 60, y = 120, dx = 9, dy = 5;
        int touches = 0;
        BallView() { super(); }
        @Override public void onDraw(Canvas c) {
            Paint p = new Paint();
            c.drawColor(0xFF101018);
            p.setColor(0xFFFF2020);
            c.drawRect(10f, 10f, 220f, 60f, p);
            p.setColor(0xFF20FF20);
            c.drawCircle(x, y, 26f, p);
            p.setColor(0xFF2060FF);
            c.drawLine(0f, 320f, 412f, 320f, p);
            p.setStyle(Paint.Style.STROKE);
            p.setStrokeWidth(4f);
            p.setColor(0xFFFFFF00);
            c.drawRect(new RectF(250f, 200f, 380f, 260f), p);
            p.setStyle(Paint.Style.FILL);
            Path path = new Path();
            path.moveTo(30f, 420f);
            path.lineTo(180f, 420f);
            path.lineTo(105f, 520f);
            path.lineTo(30f, 420f);
            p.setColor(0xFFFF00FF);
            c.drawPath(path, p);
            p.setColor(0xFFFFFFFF);
            p.setTextSize(30f);
            c.drawText("BALL " + touches + " x=" + (int) x, 20f, 600f, p);
        }
        @Override public boolean onTouchEvent(MotionEvent e) {
            x = e.getX();
            y = e.getY();
            touches++;
            return true;
        }
        void step() {
            x += dx; y += dy;
            if (x > 370 || x < 40) dx = -dx;
            if (y > 300 || y < 40) dy = -dy;
        }
    }
    BallView view;
    @Override public void onCreate(Bundle b) {
        super.onCreate(b);
        view = new BallView();
        setContentView(view);
        final BallView v = view;
        new Thread(new Runnable() {
            public void run() {
                while (true) {
                    v.step();
                    v.invalidate();
                }
            }
        }).start();
    }
}
