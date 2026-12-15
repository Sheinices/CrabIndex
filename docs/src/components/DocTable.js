import { useEffect, useRef, useState } from 'react'

/** Give only tables wider than the article their own keyboard scroll target. */
export default function DocTable(props) {
  const frame = useRef(null)
  const [label, setLabel] = useState('')

  useEffect(() => {
    const node = frame.current
    const table = node.querySelector('table')
    const measure = () => {
      if (node.scrollWidth <= node.clientWidth) {
        setLabel('')
        return
      }
      const headings = [...table.querySelectorAll('thead th')].map((cell) => cell.textContent.trim())
      setLabel(headings.join(', ') || 'Таблица')
    }
    const observer = new ResizeObserver(measure)
    observer.observe(node)
    observer.observe(table)
    return () => observer.disconnect()
  }, [])

  return (
    <div
      ref={frame}
      className="doc-table"
      tabIndex={label ? 0 : undefined}
      role={label ? 'region' : undefined}
      aria-label={label || undefined}
    >
      <table {...props} />
    </div>
  )
}
