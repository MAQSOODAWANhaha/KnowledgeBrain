"""Validate native table headers against the original grid."""


def native_header_count(unit):
    grid = unit['grid']
    coordinates = {(cell.get('row'), cell.get('column')) for cell in unit.get('header_cells') or []}
    rows = {row for row, _column in coordinates}
    count = 0
    while count in rows:
        count += 1
    if not count or count >= grid['row_count'] or rows != set(range(count)):
        return None
    expected = {(cell['row'], cell['column']) for cell in grid['cells'] if cell['row'] < count}
    if coordinates != expected or any(cell['row'] < count < cell['row'] + cell.get('row_span', 1) for cell in grid['cells']):
        return None
    return count
