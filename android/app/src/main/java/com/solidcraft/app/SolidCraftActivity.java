package com.solidcraft.app;

import android.app.NativeActivity;
import android.content.ActivityNotFoundException;
import android.content.Intent;
import android.net.Uri;
import android.provider.OpenableColumns;
import android.util.Log;

import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

public final class SolidCraftActivity extends NativeActivity {
    private static final String TAG = "SolidCraft";
    private static final long MAX_DOCUMENT_BYTES = 256L * 1024L * 1024L;
    private static final ExecutorService IO = Executors.newSingleThreadExecutor(runnable -> {
        Thread thread = new Thread(runnable, "solidcraft-saf");
        thread.setDaemon(true);
        return thread;
    });

    private final ConcurrentHashMap<Integer, Boolean> pendingPickers = new ConcurrentHashMap<>();

    private native void nativeOnPickerResult(int requestCode, String pathOrUri, String sourceUri);
    private native void nativeOnPersistResult(int requestCode, String error);

    public void launchSafPicker(int requestCode, boolean save, String title) {
        Intent intent = new Intent(save
                ? Intent.ACTION_CREATE_DOCUMENT
                : Intent.ACTION_OPEN_DOCUMENT);
        intent.addCategory(Intent.CATEGORY_OPENABLE);
        intent.setType("*/*");
        if (save) {
            intent.putExtra(Intent.EXTRA_TITLE,
                    title == null || title.isEmpty() ? "SolidCraft.sc" : title);
        }

        pendingPickers.put(requestCode, save);
        try {
            startActivityForResult(intent, requestCode);
        } catch (ActivityNotFoundException | SecurityException error) {
            pendingPickers.remove(requestCode);
            Log.e(TAG, "Could not launch the document picker", error);
            nativeOnPickerResult(requestCode, null, null);
        }
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        Boolean save = pendingPickers.remove(requestCode);
        if (save == null) {
            return;
        }
        if (resultCode != RESULT_OK || data == null || data.getData() == null) {
            nativeOnPickerResult(requestCode, null, null);
            return;
        }

        Uri uri = data.getData();
        int flags = data.getFlags();
        int permissionFlags = flags
                & (Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_WRITE_URI_PERMISSION);
        if (permissionFlags != 0 && (flags & Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION) != 0) {
            try {
                getContentResolver().takePersistableUriPermission(uri, permissionFlags);
            } catch (SecurityException error) {
                Log.e(TAG, "Could not retain document permission", error);
            }
        }

        IO.execute(() -> {
            if (save) {
                nativeOnPickerResult(requestCode, uri.toString(), null);
                return;
            }
            try {
                String path = copyToPrivateFiles(uri, requestCode).getAbsolutePath();
                nativeOnPickerResult(requestCode, path, uri.toString());
            } catch (Exception error) {
                Log.e(TAG, "Could not copy the selected document", error);
                nativeOnPickerResult(requestCode, null, null);
            }
        });
    }

    public void writeSafUriFromFile(int requestCode, String uriString, String path) {
        IO.execute(() -> {
            String errorMessage = null;
            try {
                copyFileToUri(new File(path), Uri.parse(uriString));
            } catch (Exception error) {
                errorMessage = error.toString();
                Log.e(TAG, "Could not write the document", error);
            }
            nativeOnPersistResult(requestCode, errorMessage);
        });
    }

    private File copyToPrivateFiles(Uri uri, int requestCode) throws Exception {
        File directory = new File(getFilesDir(), "solidcraft/saf");
        if (!directory.isDirectory() && !directory.mkdirs()) {
            throw new java.io.IOException("Could not create the private SAF directory");
        }

        String suffix = ".sc";
        try (android.database.Cursor cursor = getContentResolver().query(
                uri, new String[]{OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (cursor != null && cursor.moveToFirst()) {
                int column = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME);
                if (column >= 0) {
                    String name = cursor.getString(column);
                    int dot = name == null ? -1 : name.lastIndexOf('.');
                    if (dot >= 0 && dot < name.length() - 1) {
                        String candidate = name.substring(dot).replaceAll("[^A-Za-z0-9._-]", "");
                        if (!candidate.isEmpty()) {
                            suffix = candidate;
                        }
                    }
                }
            }
        }

        File destination = File.createTempFile("open-" + requestCode + "-", suffix, directory);
        boolean copied = false;
        try (InputStream input = getContentResolver().openInputStream(uri);
             OutputStream output = new FileOutputStream(destination)) {
            if (input == null) {
                throw new java.io.IOException("The document provider returned no input stream");
            }
            byte[] buffer = new byte[64 * 1024];
            long total = 0;
            int count;
            while ((count = input.read(buffer)) != -1) {
                if (total > MAX_DOCUMENT_BYTES - count) {
                    throw new java.io.IOException("The selected document exceeds 256 MiB");
                }
                output.write(buffer, 0, count);
                total += count;
            }
            copied = true;
        } finally {
            if (!copied && !destination.delete()) {
                Log.w(TAG, "Could not remove an incomplete SAF copy");
            }
        }
        return destination;
    }

    private void copyFileToUri(File source, Uri uri) throws Exception {
        long length = source.length();
        if (!source.isFile() || length > MAX_DOCUMENT_BYTES) {
            throw new java.io.IOException("The design exceeds the 256 MiB SAF save limit");
        }
        try (InputStream input = new FileInputStream(source);
             OutputStream output = getContentResolver().openOutputStream(uri, "wt")) {
            if (output == null) {
                throw new java.io.IOException("The document provider returned no output stream");
            }
            byte[] buffer = new byte[64 * 1024];
            long total = 0;
            int count;
            while ((count = input.read(buffer)) != -1) {
                if (total > MAX_DOCUMENT_BYTES - count) {
                    throw new java.io.IOException("The design exceeds the 256 MiB SAF save limit");
                }
                output.write(buffer, 0, count);
                total += count;
            }
            output.flush();
        }
    }
}
