package com.playout.app;

import android.content.Context;
import android.hardware.input.InputManager;
import android.os.Handler;
import android.os.Looper;
import android.view.InputDevice;
import android.view.KeyEvent;
import android.view.MotionEvent;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.util.LinkedHashMap;
import java.util.Map;

/**
 * Reads the controllers and sends their state to the page ("pads" events) in the W3C standard gamepad layout, which
 * is what the renderer's gamepad loop already understands. The events are consumed here: the WebView would
 * otherwise turn a D-pad press into an arrow key as well, and every press would count twice.
 */
final class PadReader implements InputManager.InputDeviceListener {
    /** Standard-mapping button indices (bit i of the button mask is button i). */
    private static final int A = 0, B = 1, X = 2, Y = 3, LB = 4, RB = 5, LT = 6, RT = 7, SELECT = 8, START = 9,
            LS = 10, RS = 11, UP = 12, DOWN = 13, LEFT = 14, RIGHT = 15, GUIDE = 16;
    private static final long SEND_INTERVAL_MS = 8;

    private static final class Pad {
        String name = "Controller";
        /** Buttons held, from key events. */
        int keys;
        /** D-pad directions held, from the hat axes. */
        int hat;
        final float[] axes = new float[4];
        final float[] triggers = new float[2];
    }

    private final PlayOutBridge bridge;
    private final InputManager inputManager;
    private final Handler handler = new Handler(Looper.getMainLooper());
    private final Map<Integer, Pad> pads = new LinkedHashMap<>();
    private boolean sendPending;
    private boolean listening;

    PadReader(Context context, PlayOutBridge bridge) {
        this.bridge = bridge;
        this.inputManager = (InputManager) context.getSystemService(Context.INPUT_SERVICE);
    }

    void start() {
        if (listening) return;
        listening = true;
        inputManager.registerInputDeviceListener(this, handler);
    }

    /** PlayOut left the front: nothing is held any more (the releases will never arrive here). */
    void stop() {
        if (listening) {
            listening = false;
            inputManager.unregisterInputDeviceListener(this);
        }
        pads.clear();
        send();
    }

    private static boolean isPadSource(int source) {
        return (source & InputDevice.SOURCE_GAMEPAD) == InputDevice.SOURCE_GAMEPAD
                || (source & InputDevice.SOURCE_JOYSTICK) == InputDevice.SOURCE_JOYSTICK;
    }

    private static int buttonOf(int keyCode) {
        switch (keyCode) {
            case KeyEvent.KEYCODE_BUTTON_A:
                return A;
            case KeyEvent.KEYCODE_BUTTON_B:
                return B;
            case KeyEvent.KEYCODE_BUTTON_X:
                return X;
            case KeyEvent.KEYCODE_BUTTON_Y:
                return Y;
            case KeyEvent.KEYCODE_BUTTON_L1:
                return LB;
            case KeyEvent.KEYCODE_BUTTON_R1:
                return RB;
            case KeyEvent.KEYCODE_BUTTON_L2:
                return LT;
            case KeyEvent.KEYCODE_BUTTON_R2:
                return RT;
            case KeyEvent.KEYCODE_BUTTON_SELECT:
                return SELECT;
            case KeyEvent.KEYCODE_BUTTON_START:
                return START;
            case KeyEvent.KEYCODE_BUTTON_THUMBL:
                return LS;
            case KeyEvent.KEYCODE_BUTTON_THUMBR:
                return RS;
            case KeyEvent.KEYCODE_DPAD_UP:
                return UP;
            case KeyEvent.KEYCODE_DPAD_DOWN:
                return DOWN;
            case KeyEvent.KEYCODE_DPAD_LEFT:
                return LEFT;
            case KeyEvent.KEYCODE_DPAD_RIGHT:
                return RIGHT;
            case KeyEvent.KEYCODE_BUTTON_MODE:
                return GUIDE;
            default:
                return -1;
        }
    }

    private Pad padOf(InputDevice device, int deviceId) {
        Pad pad = pads.get(deviceId);
        if (pad == null) {
            pad = new Pad();
            if (device != null && device.getName() != null) pad.name = device.getName();
            pads.put(deviceId, pad);
        }
        return pad;
    }

    /** A controller's button: recorded and consumed. Anything else (a keyboard, a TV remote) is left to the page. */
    boolean onKey(KeyEvent event) {
        int button = buttonOf(event.getKeyCode());
        if (button < 0) return false;
        InputDevice device = event.getDevice();
        boolean fromPad = isPadSource(event.getSource())
                || (device != null && isPadSource(device.getSources()) && !device.isVirtual());
        if (!fromPad) return false;
        Pad pad = padOf(device, event.getDeviceId());
        int bit = 1 << button;
        if (event.getAction() == KeyEvent.ACTION_DOWN) pad.keys |= bit;
        else if (event.getAction() == KeyEvent.ACTION_UP) pad.keys &= ~bit;
        scheduleSend();
        return true;
    }

    private static float axis(MotionEvent event, InputDevice device, int axis) {
        float value = event.getAxisValue(axis);
        if (device != null) {
            InputDevice.MotionRange range = device.getMotionRange(axis, event.getSource());
            if (range != null && Math.abs(value) <= range.getFlat()) return 0f;
        }
        return value;
    }

    private static boolean hasAxis(InputDevice device, int axis) {
        return device != null && device.getMotionRange(axis) != null;
    }

    /** Sticks, triggers and the hat (the D-pad of most controllers). */
    boolean onMotion(MotionEvent event) {
        if ((event.getSource() & InputDevice.SOURCE_JOYSTICK) != InputDevice.SOURCE_JOYSTICK
                || event.getAction() != MotionEvent.ACTION_MOVE) {
            return false;
        }
        InputDevice device = event.getDevice();
        Pad pad = padOf(device, event.getDeviceId());
        pad.axes[0] = axis(event, device, MotionEvent.AXIS_X);
        pad.axes[1] = axis(event, device, MotionEvent.AXIS_Y);
        // The right stick is Z / RZ on most controllers, RX / RY on some.
        boolean zAxes = hasAxis(device, MotionEvent.AXIS_Z) || !hasAxis(device, MotionEvent.AXIS_RX);
        pad.axes[2] = axis(event, device, zAxes ? MotionEvent.AXIS_Z : MotionEvent.AXIS_RX);
        pad.axes[3] = axis(event, device, zAxes ? MotionEvent.AXIS_RZ : MotionEvent.AXIS_RY);
        pad.triggers[0] = Math.max(event.getAxisValue(MotionEvent.AXIS_LTRIGGER),
                event.getAxisValue(MotionEvent.AXIS_BRAKE));
        pad.triggers[1] = Math.max(event.getAxisValue(MotionEvent.AXIS_RTRIGGER),
                event.getAxisValue(MotionEvent.AXIS_GAS));
        float hatX = event.getAxisValue(MotionEvent.AXIS_HAT_X);
        float hatY = event.getAxisValue(MotionEvent.AXIS_HAT_Y);
        int hat = 0;
        if (hatY < -0.5f) hat |= 1 << UP;
        if (hatY > 0.5f) hat |= 1 << DOWN;
        if (hatX < -0.5f) hat |= 1 << LEFT;
        if (hatX > 0.5f) hat |= 1 << RIGHT;
        pad.hat = hat;
        scheduleSend();
        return true;
    }

    private void scheduleSend() {
        if (sendPending) return;
        sendPending = true;
        handler.postDelayed(() -> {
            sendPending = false;
            send();
        }, SEND_INTERVAL_MS);
    }

    private void send() {
        try {
            JSONArray list = new JSONArray();
            for (Map.Entry<Integer, Pad> entry : pads.entrySet()) {
                Pad pad = entry.getValue();
                JSONObject o = new JSONObject();
                o.put("id", "pad:" + entry.getKey());
                o.put("name", pad.name);
                o.put("buttons", pad.keys | pad.hat);
                JSONArray axes = new JSONArray();
                for (float v : pad.axes) axes.put(clean(v));
                o.put("axes", axes);
                JSONArray triggers = new JSONArray();
                for (float v : pad.triggers) triggers.put(clean(Math.max(0f, Math.min(1f, v))));
                o.put("triggers", triggers);
                list.put(o);
            }
            JSONObject payload = new JSONObject();
            payload.put("pads", list);
            bridge.emit("pads", payload);
        } catch (JSONException ignored) {
            // Only thrown for NaN or infinite numbers, which clean() rules out.
        }
    }

    private static double clean(float value) {
        if (Float.isNaN(value) || Float.isInfinite(value)) return 0d;
        return Math.round(value * 1000f) / 1000d;
    }

    @Override
    public void onInputDeviceAdded(int deviceId) {
    }

    @Override
    public void onInputDeviceRemoved(int deviceId) {
        if (pads.remove(deviceId) != null) send();
    }

    @Override
    public void onInputDeviceChanged(int deviceId) {
    }
}
