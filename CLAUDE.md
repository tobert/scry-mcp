# Scry MCP

scry-mcp is an MCP built in rust with two tools: `whiteboard()` and `whiteboard_list()`.
A whiteboard call includes python code for generating SVG. An optional `alt` parameter
is embedded as `<desc>` in the SVG and as an iTXt Description chunk in the PNG.

SVGs are validated as well-formed XML before rendering, so model mistakes like
unescaped `&` or `--` inside comments fail with a clear XML parse error rather
than a cryptic renderer error.

The pyO3 python interpreter has advisory sandboxing to prevent mistakes, but is not intended
as a security measure. Use virtual machines or containers to help with that.

