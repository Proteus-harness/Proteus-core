"""Run with python3 -B -m unittest discover -s examples/mcp."""
import base64
import io
import json
from pathlib import Path
import shutil
import tempfile
import unittest

import background_gui as bridge
import gui_video as video


class VideoTests(unittest.TestCase):
    def test_discovery_is_opt_in(self):
        self.assertNotIn('record', bridge.tools_for_state_home('/private'))
        portable = bridge.tools_for_state_home('/private', True)
        self.assertNotIn('native', portable['video_read']['inputSchema']['properties'])
        native = bridge.tools_for_state_home('/private', True, True)
        self.assertIn('native', native['video_read']['inputSchema']['properties'])
        self.assertIn('session', native['record']['inputSchema']['required'])
        for args in [{'x': 3}, {'y': 4}, {'x': 3, 'y': 4, 'pixels': 8}, {'duration_ms': 6001}]:
            with self.assertRaises(ValueError):
                bridge.call_tool(None, None, '/private', 'record', native['record']['inputSchema'],
                                 dict(session='private-test', window=7, **args))

    def test_half_open_and_bounded(self):
        self.assertEqual(video.sample_times(.25, 2, 4, 1), [.25, .5, .75])
        for args in [(0, 2, 12), (0, 1, 16), (1, 1, 2), (-1, 2, 4), (0, 1, float('nan'))]:
            with self.assertRaises(ValueError):
                video.sample_times(*args, 3)
        with self.assertRaises(ValueError):
            video.region({'crop': {'width': 30, 'height': 1, 'x': 12, 'y': 0}}, (32, 32))

    @unittest.skipUnless(shutil.which('ffmpeg'), 'needs ffmpeg and libx264')
    def test_timed_private_reads(self):
        try:
            from PIL import Image
        except ImportError:
            self.skipTest('needs Pillow')
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            clips = video.Clips(None, root, root)
            path = root / 'private.mp4'
            for i, color in enumerate(['red', 'blue']):
                Image.new('RGB', (64, 32), color).save(root / f'{i}.png')
            video.encode(root, path, [0, 600], 1000)
            meta = dict(duration_seconds=1, width=64, height=32, source_fps=2, has_audio=False)
            clips.clips['test'] = ('session-a', path, meta, [0, 600])
            call = dict(type='video_metadata_call', execution='client', video_id='test')

            def read(session):
                return clips.read(session, dict(video_id='test', native=json.dumps(call)))

            with self.assertRaises(ValueError):
                read('another-session')
            self.assertEqual(read('session-a'), (meta, []))
            call.update(type='video_read_call', status='completed', frames={
                'fps': 4, 'crop': dict(width=20, height=25, x=1, y=2), 'size': dict(width=10, height=16)})
            header, frames = read('session-a')
            self.assertEqual(header['source_ms'], [0, 0, 0, 600])
            self.assertEqual(header['timestamps'], [0, .25, .50, .75])
            for i, frame in enumerate(frames):
                with Image.open(io.BytesIO(base64.b64decode(frame['data']))) as image:
                    self.assertEqual(image.size, (10, 16))
                    self.assertGreater(image.getpixel((2, 4))[2 if i == 3 else 0], 210)


if __name__ == '__main__':
    unittest.main()
