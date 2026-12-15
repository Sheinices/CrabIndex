import Link from '@docusaurus/Link'
import useBaseUrl from '@docusaurus/useBaseUrl'
import styles from './Hero.module.css'

export default function Hero() {
  const logo = useBaseUrl('/img/icon.png')
  return (
    <header className={styles.hero}>
      <h1 className={styles.title}>
        <img src={logo} alt="" width="52" height="52" />
        CrabIndex
      </h1>
      <p className={styles.tagline}>
        Агрегатор торрент-трекеров для <a href="https://t.me/prisma_party">Prisma</a>, Lampa, Sonarr и Prowlarr.
        Сервер на Rust хранит раздачи в FileDB и поддерживает API Jackett, Torznab и Prowlarr.
      </p>
      <nav className={styles.buttons} aria-label="Начало работы">
        <Link className="button button--primary" to="/quickstart/">Быстрый старт</Link>
        <Link className="button button--secondary" to="/api-reference/overview/">Справочник API</Link>
        <a href="/" target="_self">Открыть веб-интерфейс</a>
      </nav>
      <nav className={styles.guides} aria-label="Управление сервером">
        <Link to="/admin/">Админ-панель</Link>
        <Link to="/configuration/overview/">Настройки</Link>
        <Link to="/admin/#обновление-из-панели">Обновление</Link>
        <Link to="/operations/troubleshooting/">Решение проблем</Link>
      </nav>
    </header>
  )
}
