# Transforming documents

Press `P` to try an experimental document conversion with embedded Weavon. This action works even
when peek can only show a file as source or hex. It never changes the original file.

1. Choose Markdown, HTML, Text, Terminal, or PDF with Up/Down or Tab. You can also type a format
   name. No destination is selected initially. The prompt shows the suggested source format.
2. For unknown inputs, choose the source format first. Press Ctrl+R in the destination chooser to
   override a suggested source format.
3. Press Enter to convert. Escape cancels the dialog or requests cancellation of a running
   conversion.

PDF is available when peek can load Pdfium. Weavon generates PDF internally. No TeX installation,
browser, or Weavon executable is needed.

The result opens in **Transformed**, alongside the document's other views. Use Tab or Shift+Tab to
switch views. The transformed document uses the normal viewer for its destination: text supports its
usual search and scrolling controls, and PDF supports paging, fit, zoom, rotation, and pan. Each
view retains its own reading position. Source, Hex, and Info still describe the original file. Info
also records the conversion format, size, and warnings.

Press `P` again to choose a different conversion of the original document. A successful conversion
replaces the previous Transformed view. A failed or cancelled conversion leaves that view intact.
The result stays in memory until it is replaced or the document closes. Nothing is saved unless you
use an existing explicit save or extraction action. Lowercase `p` keeps its previous-item action.

## Terminal output

Choose **Terminal** to use Weavon's terminal formatting, including headings, styled code, lists,
tables, footnotes, textual image placeholders, and limited Unicode math. You can also type `ansi` or
`sgr` in the destination chooser. Peek validates the result with the same decoder as `--sgr`. It
doesn't forward arbitrary escape codes.

Conversion uses the terminal's available content width when you confirm the destination. Terminal
starts without line numbers or extra soft wrapping, so Peek preserves Weavon's paragraph and table
layout. Press `w` to toggle wrapping or `l` to toggle line numbers. Resizing changes the viewport.
It doesn't rerun conversion. Press `P` again to generate a layout for the new width. Info records
the width used for conversion.

Terminal uses Weavon's terminal palette, rather than Peek's syntax theme. Images remain text
placeholders, and math uses textual approximations. It doesn't provide PDF typesetting or graphical
image output.

OSC 8 hyperlinks stay clickable in terminals that support them. Use your terminal's link gesture,
often a modified click. Peek doesn't open links itself. Unsupported terminals display the labels.
See [Styled terminal text](../file-types/source-code.md#styled-terminal-text) for link validation
and output limits.

## Source formats

The source chooser includes Markdown, HTML, DOCX, ODT, RTF, EPUB, notebooks, AsciiDoc,
reStructuredText (`rst`), Org, Djot, wiki markup, Textile, Muse, txt2tags (`t2t`), man/mdoc, POD,
LaTeX, Typst, DocBook, JATS, BITS, FictionBook (`fb2`), FODT, OPML, and bibliography formats.
Unknown or ambiguous files require an explicit source choice. For example, an XML file might be
DocBook or JATS. Generic XML is not itself a document format. Open a contained file before
converting it. Directories, PDF input, presentations, and spreadsheets are not supported by this
experiment.

## Limits

Conversion can simplify formatting or omit unsupported constructs. Markdown and HTML results use
peek's existing rendering capabilities. Image references do not become inline graphical images.
LaTeX and Typst previews do not execute the full typesetting languages.

Conversion cannot read external includes, fetch images, load project configuration, execute filters,
or run document code. Self-contained embedded media can be retained when supported. Missing
resources and unsupported features appear as conversion warnings. Bibliographies use Weavon's
built-in citation style.

Input and generated output are each limited to 32 MiB. Additional nesting, archive, and table limits
apply. A conversion has a cooperative 30-second deadline. Escape requests cancellation. It may take
time for the converter to stop. Only one conversion runs at a time.

Ordinary file opening, print output, and automatic file detection do not invoke Weavon.
