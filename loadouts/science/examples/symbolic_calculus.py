# Exact calculus with sympy; the last value is displayed as LaTeX.
x = sp.symbols("x")
f = sp.exp(-x) * sp.sin(x)
print("derivative:", sp.diff(f, x))
sp.integrate(f, (x, 0, sp.oo))
