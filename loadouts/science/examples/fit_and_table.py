# Fit a line to noisy data with scipy, then summarize residuals in a DataFrame.
from scipy import stats

rng = np.random.default_rng(0)
x = np.arange(20, dtype=float)
y = 2.5 * x + 1.0 + rng.normal(0, 1.0, x.size)
fit = stats.linregress(x, y)
df = pd.DataFrame({"x": x, "y": y, "residual": y - (fit.slope * x + fit.intercept)})
print(f"slope={fit.slope:.3f} intercept={fit.intercept:.3f} r={fit.rvalue:.4f}")
df.describe().round(3)
