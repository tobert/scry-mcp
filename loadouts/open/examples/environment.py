# Look around: interpreter, working directory and a subprocess.
import platform

print("python", sys.version.split()[0], "on", platform.system())
print("cwd:", pathlib.Path.cwd())
out = subprocess.run(["echo", "hello from a subprocess"], capture_output=True, text=True, check=True)
out.stdout.strip()
