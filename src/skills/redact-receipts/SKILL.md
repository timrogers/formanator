---
name: redact-receipts
description: Check receipts for sensitive data and redact it before submitting Forma claims with Formanator.
---

# Redact receipts before submitting claims

Receipts passed to Formanator's `create_claim` tool are uploaded to Forma unchanged. Treat privacy as a real concern: receipts often contain more than the claim needs.

1. Before submitting, read each receipt and look for data the user may not want to share, such as login PINs, passwords, customer or account numbers, full card or bank account numbers, national ID numbers, and details about other people. Utility bills often include login credentials.
2. Tell the user what you found and ask before redacting. Don't decide for them that it's fine to share.
3. Redact a copy and keep the original unchanged.
4. Remove the text rather than covering it. A box drawn over a PDF can leave the text selectable and searchable. For PDFs, use [PyMuPDF](https://pymupdf.readthedocs.io/):

   ```python
   import pymupdf

   doc = pymupdf.open("receipt.pdf")
   for page in doc:
       for value in ["1234", "s3cret"]:
           for rect in page.search_for(value):
               page.add_redact_annot(rect, fill=(0, 0, 0))
       page.apply_redactions()
   doc.save("receipt-redacted.pdf", garbage=4, deflate=True)
   ```

   For images, paint over the area and save a new flattened file.
5. Verify the copy by extracting its text again (`page.get_text()` for PDFs). Confirm the sensitive values are gone and the amount, date and merchant are still present.
6. Submit the redacted copy.
