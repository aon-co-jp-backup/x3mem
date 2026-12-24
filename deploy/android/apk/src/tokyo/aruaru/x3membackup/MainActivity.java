package tokyo.aruaru.x3membackup;

import android.app.Activity;
import android.content.Intent;
import android.database.Cursor;
import android.net.Uri;
import android.os.Bundle;
import android.provider.DocumentsContract;
import android.provider.DocumentsContract.Document;
import android.provider.OpenableColumns;
import android.view.View;
import android.view.WindowManager;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;

import java.io.*;
import java.security.MessageDigest;
import java.text.SimpleDateFormat;
import java.util.*;
import java.util.zip.*;

/**
 * Copy-only phone backup. Source folders are only listed and read; this app
 * never calls delete, rename or move, and writes only to files it has just
 * created at the destination the user picked.
 */
public class MainActivity extends Activity {
    private static final int PICK_SOURCE = 1, PICK_FILE = 2, PICK_DIR = 3;
    private static final long PART_BYTES = 18L * 1024 * 1024;

    private final List<Uri> sources = new ArrayList<>();
    private final ArrayList<Uri> parts = new ArrayList<>();
    private final List<Button> buttons = new ArrayList<>();
    private TextView list, log;
    private Button share;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        int pad = (int) (16 * getResources().getDisplayMetrics().density);
        box.setPadding(pad, pad * 2, pad, pad * 2);
        text(box, "コピー専用バックアップ（元のファイルは削除も変更もしません）\n"
                + "Copy-only backup (your files are never deleted or changed)\n");
        button(box, "1. バックアップするフォルダを追加 / Add a folder to back up", v -> pickTree(PICK_SOURCE));
        list = text(box, "（未選択 / none）");
        button(box, "2a. 1つのZIPに保存（Googleドライブ等） / Save one ZIP (Drive etc.)", v -> {
            if (ready()) {
                startActivityForResult(new Intent(Intent.ACTION_CREATE_DOCUMENT)
                        .addCategory(Intent.CATEGORY_OPENABLE).setType("application/zip")
                        .putExtra(Intent.EXTRA_TITLE, "phone-" + stamp() + ".zip"), PICK_FILE);
            }
        });
        button(box, "2b. 18MBずつに分割して保存（メール添付用） / Save in 18 MB parts (for mail)", v -> {
            if (ready()) pickTree(PICK_DIR);
        });
        share = button(box, "3. 分割ファイルを送る（Gmail・FTPアプリ等） / Share the parts", v -> share());
        share.setEnabled(false);
        log = text(box, "\n二重化: 保存先を変えて2回実行してください。\nFor two copies, run again with another destination.\n\n"
                + "含まれないもの: アプリ内データ（チャット、ゲーム、認証アプリ、銀行）、SMS、連絡先。\n"
                + "Not included: app-private data (chats, games, authenticators, banking), SMS, contacts.\n");
        ScrollView scroll = new ScrollView(this);
        scroll.addView(box);
        scroll.setFitsSystemWindows(true);
        setContentView(scroll);
    }

    private TextView text(LinearLayout box, String s) {
        TextView t = new TextView(this);
        t.setText(s);
        t.setTextIsSelectable(true);
        box.addView(t);
        return t;
    }

    private Button button(LinearLayout box, String s, View.OnClickListener l) {
        Button b = new Button(this);
        b.setText(s);
        b.setAllCaps(false);
        b.setOnClickListener(l);
        box.addView(b);
        buttons.add(b);
        return b;
    }

    private void pickTree(int request) {
        startActivityForResult(new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE), request);
    }

    private boolean ready() {
        if (sources.isEmpty()) say("先にフォルダを追加してください / Add a folder first");
        return !sources.isEmpty();
    }

    private static String stamp() {
        return new SimpleDateFormat("yyyyMMdd-HHmmss", Locale.US).format(new Date());
    }

    private void say(String s) {
        runOnUiThread(() -> log.append("\n" + s));
    }

    @Override
    protected void onActivityResult(int request, int result, Intent data) {
        if (result != RESULT_OK || data == null || data.getData() == null) return;
        Uri uri = data.getData();
        if (request == PICK_SOURCE) {
            if (!sources.contains(uri)) sources.add(uri);
            StringBuilder s = new StringBuilder();
            for (Uri u : sources) s.append("• ").append(DocumentsContract.getTreeDocumentId(u)).append('\n');
            list.setText(s.toString());
            return;
        }
        boolean split = request == PICK_DIR;
        busy(true);
        parts.clear();
        new Thread(() -> {
            try {
                backup(uri, split);
            } catch (Throwable e) {
                parts.clear();
                say("❌ 失敗しました。この保存分は使わないでください / FAILED, do not rely on this copy: " + e);
            }
            runOnUiThread(() -> busy(false));
        }).start();
    }

    private void busy(boolean on) {
        for (Button b : buttons) b.setEnabled(!on);
        share.setEnabled(!on && !parts.isEmpty());
        if (on) getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        else getWindow().clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
    }

    private void backup(Uri dest, boolean split) throws Exception {
        Uri dir = null;
        OutputStream raw;
        if (split) {
            Uri root = DocumentsContract.buildDocumentUriUsingTree(dest, DocumentsContract.getTreeDocumentId(dest));
            dir = create(root, Document.MIME_TYPE_DIR, "x3mem-backup-" + stamp());
            raw = new PartStream(dir);
        } else {
            // Never write over an existing file.
            if (size(dest) > 0) throw new IOException("既存のファイルは上書きしません / refusing to overwrite a file");
            raw = getContentResolver().openOutputStream(dest, "w");
        }
        say("保存中 / Copying…");
        MessageDigest written = MessageDigest.getInstance("SHA-256");
        List<String> skipped = new ArrayList<>();
        int[] count = {0};
        Set<String> names = new HashSet<>();
        try (ZipOutputStream zip = new ZipOutputStream(new BufferedOutputStream(
                new java.security.DigestOutputStream(raw, written), 1 << 16))) {
            zip.setLevel(Deflater.BEST_SPEED);
            for (Uri tree : sources) {
                String id = DocumentsContract.getTreeDocumentId(tree);
                String top = id.substring(Math.max(id.lastIndexOf('/'), id.lastIndexOf(':')) + 1);
                walk(zip, tree, id, top.isEmpty() ? "storage" : top, names, skipped, count);
            }
        }
        String hash = hex(written.digest());

        say("確認中（読み直し） / Verifying…");
        MessageDigest read = MessageDigest.getInstance("SHA-256");
        InputStream in;
        if (split) {
            List<InputStream> streams = new ArrayList<>();
            for (Uri p : parts) streams.add(new LazyStream(p));
            in = new SequenceInputStream(Collections.enumeration(streams));
        } else {
            in = getContentResolver().openInputStream(dest);
        }
        int entries = 0;
        byte[] buf = new byte[1 << 16];
        try (InputStream digest = new java.security.DigestInputStream(new BufferedInputStream(in), read)) {
            ZipInputStream zin = new ZipInputStream(digest);
            while (zin.getNextEntry() != null) {
                while (zin.read(buf) >= 0) { /* reading checks the CRC */ }
                entries++;
            }
            while (digest.read(buf) >= 0) { /* rest of the archive */ }
        }
        if (entries != count[0] || !hash.equals(hex(read.digest()))) throw new IOException("verification mismatch");

        if (split) {
            String restore = "Restore / 復元\n  Linux, Mac, Termux: cat phone.zip.part-* > phone.zip\n"
                    + "  Windows: copy /b phone.zip.part-* phone.zip\n\nSHA-256 of phone.zip: " + hash + "\n";
            Uri note = create(dir, "application/octet-stream", "RESTORE.txt");
            try (OutputStream o = getContentResolver().openOutputStream(note, "w")) {
                o.write(restore.getBytes("UTF-8"));
            }
            parts.add(note);
        }
        for (String s : skipped) say("読めませんでした / unreadable: " + s);
        say((skipped.isEmpty() ? "✅ 完了・確認済み / Done and verified" : "⚠ 一部が含まれていません / INCOMPLETE")
                + ": " + count[0] + " files" + (split ? ", " + (parts.size() - 1) + " parts" : "") + "\nSHA-256 " + hash);
    }

    private void walk(ZipOutputStream zip, Uri tree, String id, String path, Set<String> names,
                      List<String> skipped, int[] count) throws IOException {
        Uri children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, id);
        String[] cols = {Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME, Document.COLUMN_MIME_TYPE};
        List<String[]> rows = new ArrayList<>();
        try (Cursor c = getContentResolver().query(children, cols, null, null, null)) {
            if (c == null) {
                skipped.add(path);
                return;
            }
            while (c.moveToNext()) rows.add(new String[]{c.getString(0), c.getString(1), c.getString(2)});
        } catch (RuntimeException e) {
            skipped.add(path);
            return;
        }
        for (String[] r : rows) {
            String name = path + "/" + r[1].replace('/', '_').replace('\\', '_');
            if (Document.MIME_TYPE_DIR.equals(r[2])) {
                // Skip our own earlier backups so they are not packed into themselves.
                if (!r[1].startsWith("x3mem-backup")) walk(zip, tree, r[0], name, names, skipped, count);
                continue;
            }
            InputStream in;
            try {
                in = getContentResolver().openInputStream(DocumentsContract.buildDocumentUriUsingTree(tree, r[0]));
            } catch (Exception e) {
                skipped.add(name);
                continue;
            }
            if (in == null) {
                skipped.add(name);
                continue;
            }
            String unique = name;
            for (int n = 2; !names.add(unique); n++) unique = name + " (" + n + ")";
            try (InputStream source = in) {
                zip.putNextEntry(new ZipEntry(unique));
                byte[] buf = new byte[1 << 16];
                int n;
                while ((n = source.read(buf)) >= 0) zip.write(buf, 0, n);
                zip.closeEntry();
            }
            if (++count[0] % 100 == 0) say(count[0] + " files…");
        }
    }

    private Uri create(Uri parent, String mime, String name) throws IOException {
        Uri u = DocumentsContract.createDocument(getContentResolver(), parent, mime, name);
        if (u == null) throw new IOException("cannot create " + name);
        return u;
    }

    private long size(Uri uri) {
        try (Cursor c = getContentResolver().query(uri, new String[]{OpenableColumns.SIZE}, null, null, null)) {
            return c != null && c.moveToFirst() && !c.isNull(0) ? c.getLong(0) : 0;
        }
    }

    private static String hex(byte[] b) {
        StringBuilder s = new StringBuilder();
        for (byte x : b) s.append(String.format("%02x", x & 255));
        return s.toString();
    }

    private void share() {
        Intent send = new Intent(Intent.ACTION_SEND_MULTIPLE).setType("application/octet-stream")
                .putParcelableArrayListExtra(Intent.EXTRA_STREAM, parts)
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
        android.content.ClipData clip = android.content.ClipData.newRawUri("backup", parts.get(0));
        for (int i = 1; i < parts.size(); i++) clip.addItem(new android.content.ClipData.Item(parts.get(i)));
        send.setClipData(clip);
        startActivity(Intent.createChooser(send, "Share"));
    }

    /** Writes one byte stream as phone.zip.part-0001, -0002, … */
    private class PartStream extends OutputStream {
        private final Uri dir;
        private OutputStream out;
        private long used;

        PartStream(Uri dir) {
            this.dir = dir;
        }

        @Override
        public void write(int b) throws IOException {
            write(new byte[]{(byte) b}, 0, 1);
        }

        @Override
        public void write(byte[] b, int off, int len) throws IOException {
            while (len > 0) {
                if (out == null || used == PART_BYTES) {
                    close();
                    Uri part = create(dir, "application/octet-stream",
                            String.format(Locale.US, "phone.zip.part-%04d", parts.size() + 1));
                    parts.add(part);
                    out = getContentResolver().openOutputStream(part, "w");
                    used = 0;
                }
                int n = (int) Math.min(len, PART_BYTES - used);
                out.write(b, off, n);
                used += n;
                off += n;
                len -= n;
            }
        }

        @Override
        public void close() throws IOException {
            if (out != null) out.close();
            out = null;
            used = 0;
        }
    }

    /** Opens a part only when it is reached, so many parts do not exhaust file handles. */
    private class LazyStream extends InputStream {
        private final Uri uri;
        private InputStream in;

        LazyStream(Uri uri) {
            this.uri = uri;
        }

        private InputStream in() throws IOException {
            if (in == null) in = getContentResolver().openInputStream(uri);
            return in;
        }

        @Override
        public int read() throws IOException {
            return in().read();
        }

        @Override
        public int read(byte[] b, int off, int len) throws IOException {
            return in().read(b, off, len);
        }

        @Override
        public void close() throws IOException {
            if (in != null) in.close();
        }
    }
}
