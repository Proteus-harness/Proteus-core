"""Short silent clips of one private niri window. No host or path-based sources."""

import base64
import bisect
import io
import json
import math
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import uuid

MAX_FRAMES = 12
MAX_BYTES = 1024 * 1024
MAX_PIXELS = 2560 * 1440


def register(tools, tool, native):
    def integer(low, high):
        return {"type": "integer", "minimum": low, "maximum": high}

    tools["record"] = tool(
        "Record a silent video of one private window (2 s by default). Optionally scroll at "
        "the current pointer OR click x,y once after 200 ms. Click uses whole-output coordinates "
        "from a fresh screenshot, not video coordinates. Read with video_read.",
        {"window": integer(1, 2**64 - 1), "duration_ms": integer(500, 6000),
         "fps": integer(1, 15), "pixels": integer(-10000, 10000),
         "x": integer(0, 8191), "y": integer(0, 8191)}, ("window",),
    )
    read = {"video_id": {"type": "string", "minLength": 32, "maxLength": 100},
            "start_ms": integer(0, 5999), "end_ms": integer(1, 6000), "fps": integer(1, 15)}
    if native:
        read["native"] = {"type": "string", "minLength": 2, "maxLength": 4096,
                          "description": "Reserved for native Responses video calls."}
    tools["video_read"] = tool(
        "Inspect a private recording over [start_ms,end_ms); default first second at 6 fps. "
        "At most 12 frames per read. Times are relative to the start of the recording.",
        read, ("video_id",),
    )


def ffmpeg(directory, *args):
    try:
        subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-nostdin", *args],
                       cwd=directory, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, timeout=6, check=True)
    except (OSError, subprocess.SubprocessError) as exc:
        raise ValueError("Video codec unavailable or timed out; check ffmpeg and libx264") from exc


def capture(stream, directory, duration, action):
    """Timestamp actual frames, not the requested rate. Bound the temporary spool."""
    stamps = []
    first = time.monotonic()
    deadline = first + 2
    previous = None
    size = None
    total = 0
    action_time = None
    try:
        stream.start()
        while time.monotonic() < deadline:
            sample = stream.latest()
            if sample.closed or sample.error:
                raise ValueError("Private window unavailable; check clipboard-free observer support")
            frame = sample.frame
            if frame is not None and previous != frame.sequence:
                if size is None:
                    first = frame.timestamp
                    deadline = first + duration
                    size = (frame.width, frame.height)
                if size != (frame.width, frame.height):
                    raise ValueError("Window resized while recording; retry with a stable window size")
                total += len(frame.data)
                if frame.width * frame.height > MAX_PIXELS or total > 64 * MAX_BYTES or len(stamps) >= 96:
                    raise ValueError("Recording exceeds budget; reduce the window or clip duration")
                stamp = round((frame.timestamp - first) * 1000)
                if stamp >= round(duration * 1000):
                    break
                (directory / f'{len(stamps)}.png').write_bytes(frame.data)
                stamps.append(stamp)
                previous = frame.sequence
            if action and stamps and action_time is None and time.monotonic() - first >= .20:
                action_time = round((time.monotonic() - first) * 1000)
                action()
            time.sleep(.008)
    finally:
        stream.stop()
    if len(stamps) < 2 or (action and (action_time is None or stamps[-1] <= action_time)):
        raise ValueError("Recording too short for the observed frame rate; use a longer duration")
    return size, stamps, action_time


def encode(directory, dest, stamps, end):
    # VFR: each frame lasts until the next observed timestamp. Repeat the last
    # frame at the exclusive end so ffmpeg preserves its full duration.
    lines = []
    for i, (at, until) in enumerate(zip(stamps, [*stamps[1:], end])):
        lines.extend((f'file {i}.png', 'option framerate 1000', f'duration {(until-at)/1000:.3f}'))
    lines.extend((f'file {len(stamps)-1}.png', 'option framerate 1000'))
    (directory / 'frames.txt').write_text('\n'.join(lines)+'\n')
    ffmpeg(directory, '-f', 'concat', '-safe', '0', '-i', 'frames.txt', '-an',
           '-fps_mode', 'vfr', '-c:v', 'libx264', '-threads', '2', '-preset', 'veryfast',
           '-crf', '15', '-pix_fmt', 'yuv444p', str(dest))


def checked_int(value, minimum, maximum):
    if type(value) is not int or not minimum <= value <= maximum:
        raise ValueError('Invalid video frame geometry')
    return value


def region(options, size):
    width, height = size
    box = (0, 0, width, height)
    if (crop := options.get('crop')) is not None:
        if not isinstance(crop, dict):
            raise ValueError('Invalid crop')
        x = checked_int(crop.get('x'), 0, width-1)
        y = checked_int(crop.get('y'), 0, height-1)
        width = checked_int(crop.get('width'), 1, width-x)
        height = checked_int(crop.get('height'), 1, height-y)
        box = (x, y, x+width, y+height)
    if (target := options.get('size')) is not None:
        if not isinstance(target, dict):
            raise ValueError('Invalid size')
        width = checked_int(target.get('width'), 1, 4096)
        height = checked_int(target.get('height'), 1, 4096)
        if width * height > MAX_PIXELS:
            raise ValueError('Request smaller frames')
    return box, (width, height)


def sample_times(start, end, fps, duration):
    if not all(type(v) in (float, int) and abs(v) < 1e6 for v in (start, end, fps)):
        raise ValueError('Invalid video range')
    end = min(end, duration)
    if not (0 <= start < end and .1 <= fps <= 15):
        raise ValueError('Specify a non-empty interval in the clip and 0.1–15 fps')
    count = math.ceil((end-start) * fps - 1e-9)
    if not 1 <= count <= MAX_FRAMES:
        raise ValueError('Use a shorter interval or lower fps (maximum 12 frames)')
    return [start + i / fps for i in range(count)]


def decode(path, indices, box, size):
    from PIL import Image
    unique = sorted(set(indices))
    with tempfile.TemporaryDirectory(dir=path.parent) as tmp:
        select = '+'.join(f'eq(n\\,{n})' for n in unique)
        ffmpeg(tmp, '-threads', '2', '-i', str(path), '-vf', f'select={select}',
               '-fps_mode', 'passthrough', '-threads', '1', '-start_number', '0', '%d.png')
        total = 0
        images = []
        for index in indices:
            with Image.open(Path(tmp) / f'{unique.index(index)}.png') as frame:
                data = io.BytesIO()
                frame.crop(box).resize(size, Image.Resampling.LANCZOS).convert('RGB').save(
                    data, 'JPEG', quality=84, subsampling=0)
                total += data.tell()
                if total > MAX_BYTES:
                    raise ValueError('Video result exceeds 1 MiB; request fewer or smaller frames')
                images.append({'type': 'image', 'mimeType': 'image/jpeg',
                               'data': base64.b64encode(data.getvalue()).decode('ascii')})
        return images


class Clips:
    """An MCP connection owns at most two clips. Paths never cross the wire."""

    def __init__(self, helper, state_home, directory):
        self.directory = Path(directory).resolve()
        self.clips = {}
        self.helper = helper
        self.state_home = state_home

    def stream(self, session, window, fps):
        # Import the trusted helper from the configured directory, not an app
        # in the working tree. Do not hold the session lock across input.
        if self.helper.name != 'bgui.py':
            raise ValueError('Recording requires the Codex bgui.py helper')
        sys.path.insert(0, str(self.helper.parent))
        try:
            import bgui
            from window_stream import WindowStream
            import PIL.Image  # Fail before performing an input action.
        except ImportError as exc:
            raise ValueError('Recording requires WindowStream and Pillow') from exc
        finally:
            sys.path.pop(0)
        if shutil.which('ffmpeg') is None:
            raise ValueError('Recording requires ffmpeg with libx264')
        if self.state_home is not None:
            os.environ['XDG_STATE_HOME'] = str(self.state_home)
        try:
            with bgui.locked_session(session) as (_, state):
                bgui.isolated_env(state)
                return WindowStream(state, window, fps=fps)
        except bgui.GuiError as exc:
            raise ValueError('Private session is not available') from exc

    def record(self, session, args, action):
        duration = args.get('duration_ms', 2000)
        stream = self.stream(session, args['window'], args.get('fps', 15))
        identity = session if self.state_home else 'fixed'
        video_id = f'pbg_{identity}_{uuid.uuid4().hex}'
        path = self.directory / (video_id+'.mp4')
        with tempfile.TemporaryDirectory(dir=self.directory) as raw:
            size, stamps, action_time = capture(stream, Path(raw), duration/1000, action)
            tmp = Path(raw) / 'recording.mp4'
            encode(Path(raw), tmp, stamps, duration)
            tmp.replace(path)
        meta = {'duration_seconds': duration/1000, 'width': size[0], 'height': size[1],
                'source_fps': round((len(stamps)-1)*1000 / stamps[-1], 3), 'has_audio': False}
        if len(self.clips) >= 2:
            old = next(iter(self.clips))
            self.clips.pop(old)[1].unlink(missing_ok=True)
        self.clips[video_id] = (session, path, meta, stamps)
        return {'video_id': video_id, **meta, 'samples': len(stamps), 'action_ms': action_time,
                'max_gap_ms': max(b-a for a, b in zip(stamps, stamps[1:] + [duration]))}

    def read(self, session, args):
        clip = self.clips.get(args['video_id'])
        if not clip or clip[0] != session:
            raise ValueError('Unknown or expired recording for this private session')
        _, path, meta, stamps = clip
        duration = meta['duration_seconds']
        if 'native' in args:
            request = json.loads(args['native'])
            if not isinstance(request, dict) or request.get('execution') != 'client' or request.get('video_id') != args['video_id']:
                raise ValueError('Invalid video request')
            if request.get('type') == 'video_metadata_call':
                return meta, []
            if request.get('type') != 'video_read_call' or request.get('status') != 'completed':
                raise ValueError('Only completed client video reads are supported')
            modalities = request.get('modalities') or ['frames']
            if not isinstance(modalities, list) or 'frames' not in modalities:
                raise ValueError('This recording has no sound; request frames')
            options = request.get('frames') or {}
            if not isinstance(options, dict):
                raise ValueError('Invalid frame options')
            times = sample_times(request.get('start_seconds', 0), request.get('end_seconds', duration),
                                 options.get('fps', 6), duration)
        else:
            options = {}
            start = args.get('start_ms', 0) / 1000
            times = sample_times(start, args.get('end_ms', start*1000+1000)/1000, args.get('fps', 6), duration)
        box, size = region(options, (meta['width'], meta['height']))
        indices = [bisect.bisect_right(stamps, at*1000 + 1e-7)-1 for at in times]
        return {'timestamps': times, 'source_ms': [stamps[i] for i in indices]}, decode(path, indices, box, size)
