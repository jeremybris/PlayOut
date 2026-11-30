package com.playout.app;

import android.content.Context;
import android.content.pm.PackageInfo;
import android.content.pm.PackageManager;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.LinearGradient;
import android.graphics.Paint;
import android.graphics.Rect;
import android.graphics.Shader;
import android.graphics.drawable.Drawable;
import android.util.Log;
import android.webkit.WebResourceResponse;

import androidx.annotation.NonNull;
import androidx.webkit.WebViewAssetLoader;

import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;

/**
 * Art for an installed app, drawn from its launcher icon: the icon itself, a 2:3 cover (the icon on a gradient of
 * its own colour) and a 16:9 backdrop (the icon blown up and blurred). Served to the page as /appicon/&lt;package&gt;.png,
 * /appcover/... and /apphero/..., cached as PNG files until the app is updated.
 */
final class AppArt {
    private AppArt() {
    }

    static final int ICON = 0;
    static final int COVER = 1;
    static final int HERO = 2;

    private static final String[] NAMES = {"icon", "cover", "hero"};

    static final class Handler implements WebViewAssetLoader.PathHandler {
        private final Context context;
        private final int kind;

        Handler(Context context, int kind) {
            this.context = context.getApplicationContext();
            this.kind = kind;
        }

        @Override
        public WebResourceResponse handle(@NonNull String path) {
            if (!path.endsWith(".png")) return null;
            String packageName = path.substring(0, path.length() - 4);
            if (!packageName.matches("[A-Za-z0-9._]+")) return null;
            try {
                File file = fileFor(context, packageName, kind);
                if (file == null) return null;
                return new WebResourceResponse("image/png", null, new FileInputStream(file));
            } catch (Exception e) {
                Log.w(MainActivity.TAG, "no art for " + packageName, e);
                return null;
            }
        }
    }

    /** The cached picture, drawn now when the cache has none for this version of the app. Null: no such app. */
    private static File fileFor(Context context, String packageName, int kind) throws IOException {
        PackageManager pm = context.getPackageManager();
        long stamp;
        Drawable icon;
        try {
            PackageInfo info = pm.getPackageInfo(packageName, 0);
            stamp = info.lastUpdateTime;
            icon = pm.getApplicationIcon(packageName);
        } catch (PackageManager.NameNotFoundException e) {
            return null;
        }
        File dir = new File(context.getCacheDir(), "appart");
        //noinspection ResultOfMethodCallIgnored
        dir.mkdirs();
        File file = new File(dir, NAMES[kind] + "-" + packageName + "-" + stamp + ".png");
        if (file.isFile() && file.length() > 0) return file;

        Bitmap picture;
        synchronized (AppArt.class) {
            if (file.isFile() && file.length() > 0) return file;
            Bitmap base = render(icon, 256);
            if (kind == ICON) picture = base;
            else if (kind == COVER) picture = cover(base);
            else picture = hero(base);
            File tmp = new File(dir, file.getName() + ".tmp");
            try (FileOutputStream out = new FileOutputStream(tmp)) {
                picture.compress(Bitmap.CompressFormat.PNG, 100, out);
            }
            if (!tmp.renameTo(file)) throw new IOException("cannot write " + file);
            if (picture != base) picture.recycle();
            base.recycle();
        }
        return file;
    }

    private static Bitmap render(Drawable icon, int size) {
        Bitmap bitmap = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888);
        Canvas canvas = new Canvas(bitmap);
        icon.setBounds(0, 0, size, size);
        icon.draw(canvas);
        return bitmap;
    }

    /** The average colour of the icon's opaque pixels (a dark grey for an empty icon). */
    private static int averageColor(Bitmap icon) {
        Bitmap small = Bitmap.createScaledBitmap(icon, 16, 16, true);
        long r = 0, g = 0, b = 0, n = 0;
        for (int y = 0; y < 16; y++) {
            for (int x = 0; x < 16; x++) {
                int c = small.getPixel(x, y);
                if (Color.alpha(c) < 128) continue;
                r += Color.red(c);
                g += Color.green(c);
                b += Color.blue(c);
                n++;
            }
        }
        small.recycle();
        if (n == 0) return Color.rgb(40, 40, 48);
        return Color.rgb((int) (r / n), (int) (g / n), (int) (b / n));
    }

    private static int scale(int color, float factor) {
        return Color.rgb(
                Math.min(255, Math.round(Color.red(color) * factor)),
                Math.min(255, Math.round(Color.green(color) * factor)),
                Math.min(255, Math.round(Color.blue(color) * factor)));
    }

    private static Bitmap cover(Bitmap icon) {
        int w = 600, h = 900;
        Bitmap bitmap = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
        Canvas canvas = new Canvas(bitmap);
        int color = averageColor(icon);
        Paint background = new Paint();
        background.setShader(new LinearGradient(0, 0, w, h, scale(color, 0.85f), scale(color, 0.3f),
                Shader.TileMode.CLAMP));
        canvas.drawRect(0, 0, w, h, background);
        int size = 380;
        int left = (w - size) / 2;
        int top = (h - size) / 2;
        Paint paint = new Paint(Paint.FILTER_BITMAP_FLAG | Paint.ANTI_ALIAS_FLAG);
        canvas.drawBitmap(icon, null, new Rect(left, top, left + size, top + size), paint);
        return bitmap;
    }

    private static Bitmap hero(Bitmap icon) {
        int w = 1280, h = 720;
        int color = averageColor(icon);
        // A tiny copy of the icon over its own colour, scaled back up with filtering: a soft blur of its colours.
        Bitmap tiny = Bitmap.createBitmap(16, 9, Bitmap.Config.ARGB_8888);
        Canvas tinyCanvas = new Canvas(tiny);
        tinyCanvas.drawColor(scale(color, 0.6f));
        Paint paint = new Paint(Paint.FILTER_BITMAP_FLAG);
        tinyCanvas.drawBitmap(icon, null, new Rect(2, -2, 14, 10), paint);
        Bitmap bitmap = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
        Canvas canvas = new Canvas(bitmap);
        canvas.drawBitmap(tiny, null, new Rect(0, 0, w, h), paint);
        tiny.recycle();
        // Darkened, so the game's title and the cards stay readable over it.
        canvas.drawColor(Color.argb(110, 0, 0, 0));
        return bitmap;
    }
}
