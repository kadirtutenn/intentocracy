from patcher import PatchError, apply_patch

orig = ''.join(f'line{k}\n' for k in range(1, 8))
patch = '--- a/f\n+++ b/f\n@@ -2,3 +2,3 @@\n line2\n-line3\n+LINE3\n line4\n'
assert apply_patch(orig, patch) == orig.replace('line3\n', 'LINE3\n'), 'exact hunk'
assert apply_patch('top\n' + orig, patch) == 'top\n' + orig.replace('line3\n', 'LINE3\n'), 'hunk found at offset +1'
assert apply_patch('a\nb\n', '@@ -1,0 +2,1 @@\n+m\n') == 'a\nm\nb\n', 'pure insertion'
try:
    apply_patch(orig, '@@ -3 +3 @@\n-nothere\n+x\n')
except PatchError as e:
    assert e.hunk == 1, f'hunk number {e.hunk}'
else:
    raise SystemExit('mismatching hunk did not raise PatchError')
print('smoke ok')
