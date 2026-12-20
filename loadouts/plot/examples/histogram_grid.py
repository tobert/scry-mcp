# A 2x2 grid of histograms from seeded random samples, plus a summary value.
rng = np.random.default_rng(42)
fig, axes = plt.subplots(2, 2, figsize=(7, 5), sharex=True)
samples = {}
for ax, scale in zip(axes.flat, [0.5, 1.0, 1.5, 2.0]):
    samples[scale] = rng.normal(0, scale, 1000)
    ax.hist(samples[scale], bins=30, color="tab:blue", alpha=0.7)
    ax.set_title(f"sigma = {scale}")
fig.tight_layout()
{scale: round(float(s.std()), 2) for scale, s in samples.items()}
