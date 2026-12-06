package dev.mixtapes;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.IntentFilter;
import android.media.AudioManager;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.drawable.Icon;
import android.media.MediaMetadata;
import android.media.session.MediaSession;
import android.media.session.PlaybackState;
import android.net.wifi.WifiManager;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.PowerManager;
import android.os.SystemClock;
import android.util.Log;

/**
 * Media controls and background playback. The MediaSession feeds the lock
 * screen and the quick settings player. The service holds the app in the
 * foreground state while music plays: Android cuts the network of background
 * apps and freezes them, which stalled the stream once the screen locked.
 * Its notification is the media notification.
 */
public class PlaybackService extends Service {
    private static final String TAG = "Mixtapes";
    private static final String CHANNEL = "playback";
    private static final int NOTIFICATION_ID = 1;

    // Commands for nativeCommand, matched in the Rust side.
    private static final int PLAY = 0, PAUSE = 1, TOGGLE = 2, NEXT = 3, PREVIOUS = 4, STOP = 5, SEEK = 6;
    private static final String ACTION_COMMAND = "dev.mixtapes.COMMAND";

    private static final Handler main = new Handler(Looper.getMainLooper());
    private static MediaSession session;
    private static PlaybackService running;
    private static String title = "", artist = "";
    private static Bitmap art;
    private static String artPath = "";
    private static boolean playing;
    private static long actions;

    private PowerManager.WakeLock wakeLock;
    /** Pauses when the output falls back to the speaker: headphones unplugged, Bluetooth gone. */
    private BroadcastReceiver noisy;
    private WifiManager.WifiLock wifiLock;

    /** Implemented in Rust, registered at startup. */
    private static native void nativeCommand(int command, long arg);

    /** Called from native code. Must run while the app is visible, Android refuses it later. */
    public static void start(Context context) {
        main.post(() -> {
            try {
                context.startForegroundService(new Intent(context, PlaybackService.class));
            } catch (RuntimeException e) {
                Log.w(TAG, "playback service not started", e);
            }
        });
    }

    /** Called from native code. */
    public static void stop(Context context) {
        main.post(() -> context.stopService(new Intent(context, PlaybackService.class)));
    }

    /**
     * Called from native code on every change. status: 0 stopped, 1 playing,
     * 2 paused, 3 loading.
     */
    public static void update(Context context, String newTitle, String newArtist, String album, String newArtPath,
                              long durationMs, int status, long positionMs, boolean canPrevious, boolean canNext) {
        main.post(() -> {
            if (session == null) createSession(context);
            if (!newArtPath.equals(artPath)) {
                artPath = newArtPath;
                art = newArtPath.isEmpty() ? null : BitmapFactory.decodeFile(newArtPath);
            }
            title = newTitle;
            artist = newArtist;
            MediaMetadata.Builder metadata = new MediaMetadata.Builder()
                .putString(MediaMetadata.METADATA_KEY_TITLE, newTitle)
                .putString(MediaMetadata.METADATA_KEY_ARTIST, newArtist)
                .putString(MediaMetadata.METADATA_KEY_ALBUM, album)
                .putLong(MediaMetadata.METADATA_KEY_DURATION, durationMs);
            if (art != null) metadata.putBitmap(MediaMetadata.METADATA_KEY_ALBUM_ART, art);
            session.setMetadata(metadata.build());

            playing = status == 1 || status == 3;
            int state = status == 1 ? PlaybackState.STATE_PLAYING
                : status == 2 ? PlaybackState.STATE_PAUSED
                : status == 3 ? PlaybackState.STATE_BUFFERING
                : PlaybackState.STATE_STOPPED;
            actions = PlaybackState.ACTION_PLAY | PlaybackState.ACTION_PAUSE | PlaybackState.ACTION_PLAY_PAUSE
                | PlaybackState.ACTION_STOP | (durationMs > 0 ? PlaybackState.ACTION_SEEK_TO : 0)
                | (canPrevious ? PlaybackState.ACTION_SKIP_TO_PREVIOUS : 0)
                | (canNext ? PlaybackState.ACTION_SKIP_TO_NEXT : 0);
            session.setPlaybackState(new PlaybackState.Builder()
                .setActions(actions)
                .setState(state, positionMs, status == 1 ? 1f : 0f, SystemClock.elapsedRealtime())
                .build());
            session.setActive(status != 0 || !newTitle.isEmpty());
            if (running != null) {
                running.getSystemService(NotificationManager.class).notify(NOTIFICATION_ID, running.buildNotification());
            }
        });
    }

    private static void createSession(Context context) {
        session = new MediaSession(context, "Mixtapes");
        session.setCallback(new MediaSession.Callback() {
            @Override public void onPlay() { nativeCommand(PLAY, 0); }
            @Override public void onPause() { nativeCommand(PAUSE, 0); }
            @Override public void onSkipToNext() { nativeCommand(NEXT, 0); }
            @Override public void onSkipToPrevious() { nativeCommand(PREVIOUS, 0); }
            @Override public void onStop() { nativeCommand(STOP, 0); }
            @Override public void onSeekTo(long position) { nativeCommand(SEEK, position); }
        }, main);
        Intent launch = context.getPackageManager().getLaunchIntentForPackage(context.getPackageName());
        session.setSessionActivity(PendingIntent.getActivity(context, 0, launch, PendingIntent.FLAG_IMMUTABLE));
    }

    private Notification.Action action(int icon, String label, int command) {
        Intent intent = new Intent(this, PlaybackService.class).setAction(ACTION_COMMAND).putExtra("command", command);
        PendingIntent pending = PendingIntent.getService(this, command, intent, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        return new Notification.Action.Builder(Icon.createWithResource(this, icon), label, pending).build();
    }

    /** The app's symbolic icon, made into a drawable by build-apk.sh. */
    private int smallIcon() {
        int icon = getResources().getIdentifier("ic_stat_mixtapes", "drawable", getPackageName());
        return icon != 0 ? icon : android.R.drawable.ic_media_play;
    }

    private Notification buildNotification() {
        getSystemService(NotificationManager.class)
            .createNotificationChannel(new NotificationChannel(CHANNEL, "Playback", NotificationManager.IMPORTANCE_LOW));
        Notification.Builder builder = new Notification.Builder(this, CHANNEL)
            .setSmallIcon(smallIcon())
            .setContentTitle(title.isEmpty() ? "Mixtapes" : title)
            .setContentText(artist)
            .setLargeIcon(art)
            .setOngoing(playing)
            .setVisibility(Notification.VISIBILITY_PUBLIC);
        if (session != null) {
            builder.setContentIntent(session.getController().getSessionActivity());
        }
        // Android 13 and later draw the buttons from the session's actions.
        // These are for Android 12.
        builder.addAction(action(android.R.drawable.ic_media_previous, "Previous", PREVIOUS));
        builder.addAction(playing
            ? action(android.R.drawable.ic_media_pause, "Pause", TOGGLE)
            : action(android.R.drawable.ic_media_play, "Play", TOGGLE));
        builder.addAction(action(android.R.drawable.ic_media_next, "Next", NEXT));
        Notification.MediaStyle style = new Notification.MediaStyle().setShowActionsInCompactView(0, 1, 2);
        if (session != null) style.setMediaSession(session.getSessionToken());
        return builder.setStyle(style).build();
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent != null && ACTION_COMMAND.equals(intent.getAction())) {
            nativeCommand(intent.getIntExtra("command", TOGGLE), 0);
            return START_NOT_STICKY;
        }
        try {
            startForeground(NOTIFICATION_ID, buildNotification(), ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK);
        } catch (RuntimeException e) {
            Log.w(TAG, "playback service could not enter the foreground", e);
            stopSelf();
            return START_NOT_STICKY;
        }
        running = this;
        if (wakeLock == null) {
            wakeLock = getSystemService(PowerManager.class).newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "mixtapes:playback");
            wakeLock.acquire();
        }
        if (noisy == null) {
            noisy = new BroadcastReceiver() {
                @Override public void onReceive(Context context, Intent intent) {
                    if (playing) nativeCommand(PAUSE, 0);
                }
            };
            registerReceiver(noisy, new IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY), Context.RECEIVER_NOT_EXPORTED);
        }
        if (wifiLock == null) {
            wifiLock = getSystemService(WifiManager.class).createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "mixtapes:playback");
            wifiLock.acquire();
        }
        return START_NOT_STICKY;
    }

    @Override
    public void onDestroy() {
        running = null;
        if (noisy != null) unregisterReceiver(noisy);
        noisy = null;
        if (wakeLock != null) wakeLock.release();
        if (wifiLock != null) wifiLock.release();
        wakeLock = null;
        wifiLock = null;
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
