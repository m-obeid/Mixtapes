package dev.mixtapes;

import android.content.Context;
import android.content.Intent;
import android.net.Uri;
import android.os.Environment;
import android.provider.Settings;
import android.util.Log;

/** Access to shared storage, for a download folder outside the app's own. */
public final class Storage {
    private static final String TAG = "Mixtapes";

    private Storage() {}

    /** Called from native code. True with "All files access" on, otherwise opens its settings page. */
    public static boolean allFilesAccess(Context context) {
        if (Environment.isExternalStorageManager()) return true;
        Intent intent = new Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION, Uri.parse("package:" + context.getPackageName()));
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        try {
            context.startActivity(intent);
        } catch (RuntimeException e) {
            Log.w(TAG, "all files access settings not opened", e);
        }
        return false;
    }
}
