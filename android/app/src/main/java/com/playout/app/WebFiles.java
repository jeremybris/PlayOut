package com.playout.app;

import android.content.res.AssetManager;
import android.webkit.WebResourceResponse;

import androidx.annotation.NonNull;
import androidx.webkit.WebViewAssetLoader;

import java.io.File;
import java.io.FileInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.util.HashMap;
import java.util.Locale;
import java.util.Map;

/** What the page loads from https://appassets.androidplatform.net/: the renderer (APK assets) and the media cache. */
final class WebFiles {
    private WebFiles() {
    }

    private static final Map<String, String> MIME = new HashMap<>();

    static {
        MIME.put("html", "text/html");
        MIME.put("js", "text/javascript");
        MIME.put("mjs", "text/javascript");
        MIME.put("css", "text/css");
        MIME.put("json", "application/json");
        MIME.put("map", "application/json");
        MIME.put("txt", "text/plain");
        MIME.put("svg", "image/svg+xml");
        MIME.put("png", "image/png");
        MIME.put("jpg", "image/jpeg");
        MIME.put("jpeg", "image/jpeg");
        MIME.put("webp", "image/webp");
        MIME.put("gif", "image/gif");
        MIME.put("ico", "image/x-icon");
        MIME.put("avif", "image/avif");
        MIME.put("woff", "font/woff");
        MIME.put("woff2", "font/woff2");
        MIME.put("ttf", "font/ttf");
        MIME.put("otf", "font/otf");
        MIME.put("mp3", "audio/mpeg");
        MIME.put("ogg", "audio/ogg");
        MIME.put("wav", "audio/wav");
        MIME.put("mp4", "video/mp4");
        MIME.put("webm", "video/webm");
        MIME.put("wasm", "application/wasm");
    }

    static String mimeOf(String name) {
        int dot = name.lastIndexOf('.');
        String ext = dot < 0 ? "" : name.substring(dot + 1).toLowerCase(Locale.ROOT);
        String mime = MIME.get(ext);
        return mime == null ? "application/octet-stream" : mime;
    }

    private static boolean isText(String mime) {
        return mime.startsWith("text/") || mime.equals("application/json") || mime.equals("image/svg+xml");
    }

    private static WebResourceResponse respond(String name, InputStream stream) {
        String mime = mimeOf(name);
        return new WebResourceResponse(mime, isText(mime) ? "utf-8" : null, stream);
    }

    /** A path with no way out of its folder: no "..", no absolute path, no empty segment tricks. */
    static boolean safePath(String path) {
        if (path.isEmpty() || path.startsWith("/") || path.contains("\\")) return false;
        for (String part : path.split("/")) {
            if (part.isEmpty() || part.equals(".") || part.equals("..")) return false;
        }
        return true;
    }

    /** The renderer: files of the APK under assets/&lt;folder&gt;. */
    static final class AssetHandler implements WebViewAssetLoader.PathHandler {
        private final AssetManager assets;
        private final String folder;

        AssetHandler(AssetManager assets, String folder) {
            this.assets = assets;
            this.folder = folder;
        }

        @Override
        public WebResourceResponse handle(@NonNull String path) {
            String name = path.isEmpty() ? "index.html" : path;
            if (!safePath(name)) return null;
            try {
                return respond(name, assets.open(folder + "/" + name, AssetManager.ACCESS_STREAMING));
            } catch (IOException e) {
                return null;
            }
        }
    }

    /** Downloaded and custom art: files in the app's media folder. */
    static final class MediaHandler implements WebViewAssetLoader.PathHandler {
        private final File dir;

        MediaHandler(File dir) {
            this.dir = dir;
        }

        @Override
        public WebResourceResponse handle(@NonNull String path) {
            if (!safePath(path)) return null;
            File file = new File(dir, path);
            if (!file.isFile()) return null;
            try {
                return respond(path, new FileInputStream(file));
            } catch (IOException e) {
                return null;
            }
        }
    }
}
